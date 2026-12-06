//! The host side of one wasm call: the ops a guest reaches through `chunk.call`, and its clock, randomness and output.

use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chunk_js::{
    ActionScope, Effect, Json, ReadHost,
    transaction::{MESSAGE_BYTES, Profile, Refusal, Transaction},
};
use chunk_wasm::{Clock, HostError, LogStream};
use serde::Deserialize;
use tokio_util::task::AbortOnDropHandle;

/// What a call can reach, which its function's kind decides.
pub(crate) enum Capabilities {
    Transaction(Transaction<Box<dyn ReadHost + Send>>),
    Action(ActionScope),
}

pub(crate) struct State {
    pub profile: Profile,
    pub caller: Json,
    pub env: Json,
    pub capabilities: Capabilities,
}

/// Serves one call's guest. The caller keeps a handle to its state, to take its writes and logs once the call ends.
pub(crate) struct Guest(pub Arc<Mutex<State>>);

type EffectFuture = Pin<Box<dyn Future<Output = Result<String, Refusal>> + Send>>;

enum Served {
    Ready(Result<String, Refusal>),
    Effect(EffectFuture),
}

impl Guest {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn serve(&self, op: &str, request: &[u8]) -> Served {
        let Ok(request) = std::str::from_utf8(request) else {
            return Served::Ready(Err(Refusal::Type("Host requests must be UTF-8")));
        };
        let mut state = self.state();
        let State { profile, caller, env, capabilities } = &mut *state;
        Served::Ready(match (op, capabilities) {
            ("caller", capabilities) => {
                if let Capabilities::Transaction(transaction) = capabilities {
                    transaction.read_caller();
                }
                Ok(caller.as_str().to_owned())
            }
            ("env", _) => Ok(env.as_str().to_owned()),
            ("secrets", Capabilities::Action(scope)) => encode(&scope.host().secret_names()),
            ("secret", Capabilities::Action(scope)) => {
                parse::<Named>(request).and_then(|Named { name }| encode(&scope.host().secret(&name)))
            }
            ("secrets", Capabilities::Transaction(_)) => Ok("[]".into()),
            ("secret" | "invocation", Capabilities::Transaction(_)) => Ok("null".into()),
            ("invocation", Capabilities::Action(scope)) => encode(scope.id()),
            ("log", _) => log(profile, request),
            ("digest", _) => digest(request),
            ("read", Capabilities::Transaction(transaction)) => transaction.read(request),
            ("write", Capabilities::Transaction(transaction)) => transaction.write(request).map(|()| "null".into()),
            ("schedule", Capabilities::Transaction(transaction)) => transaction.schedule(request),
            ("fetch" | "sleep" | "query" | "mutation" | "platform", Capabilities::Action(scope)) => {
                return match effect(op, request).and_then(|effect| scope.admit(effect)) {
                    Ok(effect) => Served::Effect(Box::pin(effect)),
                    Err(refusal) => Served::Ready(Err(refusal)),
                };
            }
            ("read" | "write" | "schedule", Capabilities::Action(_)) => {
                Err(Refusal::Error("API unavailable in actions".into()))
            }
            ("fetch" | "sleep" | "query" | "mutation" | "platform", Capabilities::Transaction(_)) => {
                Err(Refusal::Error("API unavailable in transactional execution".into()))
            }
            _ => Err(Refusal::Type("Unknown host operation")),
        })
    }
}

impl chunk_wasm::Host for Guest {
    fn call(
        &mut self,
        op: &str,
        request: &[u8],
        max_reply: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        let served = self.serve(op, request);
        let state = self.0.clone();
        async move {
            let result = match served {
                Served::Ready(result) => result,
                Served::Effect(effect) => {
                    // Effects run as tasks beside the guest, not on its fiber's stack.
                    let result = AbortOnDropHandle::new(tokio::spawn(effect)).await;
                    if let Capabilities::Action(scope) =
                        &mut state.lock().unwrap_or_else(PoisonError::into_inner).capabilities
                    {
                        scope.settled();
                    }
                    result.unwrap_or_else(|_| Err(Refusal::Error("Action effect failed".into())))
                }
            };
            match result {
                Ok(reply) if reply.len() <= max_reply => Ok(reply.into_bytes()),
                Ok(_) => Err(HostError::Reject(refused(&Refusal::Range("Host reply exceeds size limit")))),
                Err(refusal) => Err(HostError::Reject(refused(&refusal))),
            }
        }
    }

    fn log(&mut self, stream: LogStream, bytes: &[u8]) {
        let text = String::from_utf8_lossy(bytes);
        let level = if stream == LogStream::Stderr { "error" } else { "info" };
        // Output past the log limit is dropped: unlike `log`, a write has no way to report it.
        let _ = self.state().profile.log(level, text.strip_suffix('\n').unwrap_or(&text));
    }

    fn time(&mut self, clock: Clock) -> u64 {
        // scriptc reads the monotonic clock as it starts. It stays at zero, so only the realtime clock carries the
        // time, and reading that makes a query time-dependent.
        if clock == Clock::Monotonic {
            return 0;
        }
        let mut state = self.state();
        if let Capabilities::Transaction(transaction) = &mut state.capabilities {
            transaction.read_time();
        }
        nanoseconds(state.profile.timestamp()).unwrap_or(0)
    }

    fn random(&mut self, bytes: &mut [u8]) {
        let mut state = self.state();
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&state.profile.next_random().to_le_bytes()[..chunk.len()]);
        }
    }
}

/// A millisecond timestamp as WASI realtime nanoseconds, which can't express times before 1970 or after 2554.
pub(super) fn nanoseconds(milliseconds: i64) -> Option<u64> {
    u64::try_from(milliseconds).ok()?.checked_mul(1_000_000)
}

/// The error body a refused op replies with, which the guest raises as an exception.
fn refused(refusal: &Refusal) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({"name": refusal.name(), "message": refusal.to_string()}))
        .expect("serializable refusal")
}

fn parse<'a, T: Deserialize<'a>>(request: &'a str) -> Result<T, Refusal> {
    Ok(serde_json::from_str(request)?)
}

fn encode<T: serde::Serialize + ?Sized>(value: &T) -> Result<String, Refusal> {
    Ok(serde_json::to_string(value)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Named {
    name: String,
}

fn log(profile: &mut Profile, request: &str) -> Result<String, Refusal> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Line {
        level: String,
        message: String,
    }
    let Line { level, message } = parse(request)?;
    if !matches!(level.as_str(), "debug" | "info" | "log" | "warn" | "error") {
        return Err(Refusal::Type("Invalid log level"));
    }
    profile.log(&level, &message).map(|()| "null".into())
}

fn digest(request: &str) -> Result<String, Refusal> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Input {
        algorithm: String,
        data: String,
    }
    let Input { algorithm, data } = parse(request)?;
    let data = STANDARD.decode(data).map_err(|_| Refusal::Type("Digest data must be base64"))?;
    encode(&STANDARD.encode(chunk_js::transaction::digest(&algorithm, &data)?))
}

/// An action's effect: `request` holds the fields V8's effect of the kind `op` has.
fn effect(op: &str, request: &str) -> Result<Effect, Refusal> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sleep {
        milliseconds: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Run {
        function: String,
        arguments: serde_json::Value,
    }
    if request.len() > MESSAGE_BYTES {
        return Err(Refusal::Range("Action effect input limit"));
    }
    Ok(match op {
        "fetch" => Effect::Fetch { request: parse(request)? },
        "platform" => Effect::Platform { request: parse(request)? },
        "sleep" => Effect::Sleep { milliseconds: parse::<Sleep>(request)?.milliseconds },
        "query" => {
            let Run { function, arguments } = parse(request)?;
            Effect::Query { function, arguments }
        }
        _ => {
            let Run { function, arguments } = parse(request)?;
            Effect::Mutation { function, arguments }
        }
    })
}
