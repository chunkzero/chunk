//! Runs modules on a function runner. The runner sends back everything the guest does, and this side serves it with
//! the same [`Guest`] an in-process call uses, so reads, writes, logs and effects stay in core.

mod connection;

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
pub(crate) use chunk_proto::runner::v1::Class;
use chunk_proto::runner::v1::{Event, Invoke, Outcome, Reason, Reply, attach_request, event::Kind, outcome};
use chunk_wasm::{CallError, Clock, Host, HostError, LogStream};
use sha2::{Digest, Sha256};

use super::guest::Guest;
pub(crate) use connection::Client;
use connection::{Connection, Incoming, Lost};

/// How long loading a module at deploy may take, its upload and compile included.
const LOAD_TIMEOUT: Duration = Duration::from_mins(1);

/// What one call runs.
pub(crate) struct Request<'a> {
    pub class: Class,
    pub function: &'a str,
    pub arguments: &'a [u8],
    pub timestamp: i64,
    pub seed: u64,
    pub deadline: Instant,
    /// Whether the time spent loading the module on the runner is added to the deadline, as compiling it in process
    /// happens at deploy. Loading is bounded by [`LOAD_TIMEOUT`] either way; a call that isn't exempt waits for it
    /// within its deadline.
    pub load_exempt: bool,
    /// The most bytes of replies and event records the call may keep for replay: the memory its guest would use in
    /// process, which a runner's guest uses on the runner instead.
    pub transcript_bytes: usize,
}

/// A deployment's module on the runner, which this core uploads whenever the runner asks for it.
#[derive(Clone)]
pub(crate) struct Module {
    client: Arc<Client>,
    hash: [u8; 32],
    wasm: Bytes,
}

impl Module {
    pub fn new(client: Arc<Client>, wasm: &[u8]) -> Self {
        Self { client, hash: Sha256::digest(wasm).into(), wasm: Bytes::copy_from_slice(wasm) }
    }

    /// Loads the module on the runner now. Call this outside any async context.
    /// # Errors
    /// Reports a runner that can't be reached in time and a module it can't compile.
    pub fn preload(&self) -> Result<(), String> {
        self.client.block_on(async {
            let load = async {
                loop {
                    let connection = self.client.connection().await?;
                    if let Ok(result) = connection.load(&self.hash, self.wasm.clone()).await {
                        return result;
                    }
                }
            };
            tokio::time::timeout(LOAD_TIMEOUT, load)
                .await
                .unwrap_or_else(|_| Err("loading the module timed out".into()))
        })
    }

    /// Runs `request` on the runner until its deadline, serving its guest's operations with `guest`. A stream that
    /// breaks runs it again on a new one, replaying the replies already served. The client spaces the attempts.
    pub async fn call(&self, mut guest: Guest, request: Request<'_>) -> Result<Vec<u8>, CallError> {
        let mut deadline = request.deadline;
        let mut served = Served::new(request.transcript_bytes);
        let mut loading = Duration::ZERO;
        loop {
            let attempt = async {
                let connection = self.client.connection().await?;
                let attempted = self.attempt(&connection, &mut guest, &request, deadline, &mut served).await;
                Ok::<_, String>((connection, attempted))
            };
            let attempted = tokio::time::timeout_at(deadline.into(), attempt).await.map_err(|_| CallError::Deadline)?;
            match attempted {
                Ok((_, Ok(Some(result)))) => return result,
                Ok((connection, Ok(None))) => {
                    let started = Instant::now();
                    let limit = started + LOAD_TIMEOUT.saturating_sub(loading);
                    let until = if request.load_exempt { limit } else { limit.min(deadline) };
                    let load = connection.load(&self.hash, self.wasm.clone());
                    match tokio::time::timeout_at(until.into(), load).await {
                        Ok(Ok(Ok(())) | Err(Lost)) => {}
                        Ok(Ok(Err(error))) => return Err(CallError::Instantiate(error)),
                        Err(_) if until < limit => return Err(CallError::Deadline),
                        Err(_) => return Err(CallError::Instantiate("loading the module timed out".into())),
                    }
                    loading += started.elapsed();
                    if request.load_exempt {
                        deadline += started.elapsed();
                    }
                }
                Ok((_, Err(Lost))) => {}
                Err(error) => tracing::warn!(%error, "function runner unavailable"),
            }
        }
    }

    /// Invokes the module once on `connection`, returning its result, or `None` if the runner must load it first.
    async fn attempt(
        &self,
        connection: &Connection,
        guest: &mut Guest,
        request: &Request<'_>,
        deadline: Instant,
        served: &mut Served,
    ) -> Result<Option<Result<Vec<u8>, CallError>>, Lost> {
        let timeout = deadline.saturating_duration_since(Instant::now());
        let (id, mut incoming) = connection.invoke(Invoke {
            invocation: 0,
            module: self.hash.to_vec(),
            function: request.function.to_owned(),
            arguments: request.arguments.to_vec(),
            timestamp: request.timestamp,
            seed: request.seed,
            timeout_ms: u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX),
            class: request.class.into(),
        })?;
        let invocation = Invocation { connection, id };
        let mut seen = 0;
        while let Some(message) = incoming.recv().await {
            match message {
                Incoming::Event(Event { sequence, kind, .. }) => {
                    seen += 1;
                    let Some(kind) = kind.filter(|_| sequence == seen) else {
                        return Ok(Some(Err(violation("events out of order"))));
                    };
                    match served.serve(guest, seen, kind).await {
                        Ok(Some((rejected, body))) => {
                            let reply = Reply { invocation: id, sequence, rejected, body };
                            connection.send(attach_request::Message::Reply(reply))?;
                        }
                        Ok(None) => {}
                        Err(error) => return Ok(Some(Err(error))),
                    }
                }
                Incoming::Outcome(outcome) => {
                    drop(invocation);
                    let events = outcome.events;
                    let result = result(outcome);
                    // A module the runner must load first ran nothing. Otherwise only an outcome after every event
                    // the guest sent, each served in order, counts.
                    let complete = if result.is_none() {
                        events == 0 && seen == 0
                    } else {
                        events == seen && seen == served.len()
                    };
                    if !complete {
                        return Ok(Some(Err(violation("an outcome before its events were served"))));
                    }
                    if result.is_some() {
                        connection.completed();
                    }
                    return Ok(result);
                }
            }
        }
        Err(Lost)
    }
}

/// Cancels its invocation on the runner unless the runner ended it.
struct Invocation<'a> {
    connection: &'a Connection,
    id: u64,
}

impl Drop for Invocation<'_> {
    fn drop(&mut self) {
        self.connection.forget(self.id);
    }
}

/// What an invocation's guest did and the replies it got, in order, so a re-sent invocation replays them. It holds at
/// most `limit` bytes, counting each record's own size as well as its reply.
struct Served {
    records: Vec<Record>,
    bytes: usize,
    limit: usize,
}

/// An event's [`digest`], and the reply it got.
type Record = ([u8; 32], Option<(bool, Bytes)>);

impl Served {
    fn new(limit: usize) -> Self {
        Self { records: Vec::new(), bytes: 0, limit }
    }

    fn len(&self) -> u64 {
        self.records.len() as u64
    }

    /// Serves event `sequence`, or replays it if it was served, returning the reply a call gets. A new event is served
    /// only once room for the largest reply it can get is reserved, so nothing runs that couldn't be replayed.
    async fn serve(
        &mut self,
        guest: &mut Guest,
        sequence: u64,
        kind: Kind,
    ) -> Result<Option<(bool, Bytes)>, CallError> {
        let digest = digest(&kind);
        if let Some(reply) = self.replay(sequence, &digest) {
            return reply;
        }
        let largest = if matches!(kind, Kind::Call(_)) { chunk_contract::MODULE_MESSAGE_BYTES } else { 0 };
        if self.bytes.saturating_add(size_of::<Record>()).saturating_add(largest) > self.limit {
            return Err(CallError::OutOfMemory);
        }
        let reply = match kind {
            Kind::Call(call) => {
                Some(match guest.call(&call.op, &call.request, chunk_contract::MODULE_MESSAGE_BYTES).await {
                    Ok(body) => (false, Bytes::from(body)),
                    Err(HostError::Reject(body)) => (true, Bytes::from(body)),
                    Err(HostError::Fatal(message)) => return Err(CallError::Host(message)),
                })
            }
            Kind::Started(_) => {
                guest.started();
                None
            }
            Kind::ClockRead(_) => {
                guest.time(Clock::Realtime);
                None
            }
            Kind::Output(output) => {
                guest.log(if output.stderr { LogStream::Stderr } else { LogStream::Stdout }, &output.data);
                None
            }
        };
        self.bytes += size_of::<Record>() + reply.as_ref().map_or(0, |(_, body)| body.len());
        self.records.push((digest, reply.clone()));
        Ok(reply)
    }

    /// The reply event `sequence` got if it was served, failing if it differs from the event served then.
    fn replay(&self, sequence: u64, digest: &[u8; 32]) -> Option<Result<Option<(bool, Bytes)>, CallError>> {
        let (served, reply) = usize::try_from(sequence - 1).ok().and_then(|index| self.records.get(index))?;
        if served != digest {
            return Some(Err(violation("a re-sent invocation diverged from its first run")));
        }
        Some(Ok(reply.clone()))
    }
}

/// The SHA-256 of an event's kind and contents, each variable-length field prefixed by its length.
fn digest(kind: &Kind) -> [u8; 32] {
    let mut hasher = Sha256::new();
    let mut field = |bytes: &[u8]| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    match kind {
        Kind::Call(call) => {
            field(&[0]);
            field(call.op.as_bytes());
            field(&call.request);
        }
        Kind::Started(_) => field(&[1]),
        Kind::ClockRead(_) => field(&[2]),
        Kind::Output(output) => {
            field(&[3, u8::from(output.stderr)]);
            field(&output.data);
        }
    }
    hasher.finalize().into()
}

fn violation(what: &str) -> CallError {
    CallError::Instantiate(format!("function runner broke the protocol: {what}"))
}

/// The call's result, or `None` if the runner must load the module first.
fn result(outcome: Outcome) -> Option<Result<Vec<u8>, CallError>> {
    let failure = match outcome.result {
        Some(outcome::Result::Output(output)) => return Some(Ok(output)),
        Some(outcome::Result::Failure(failure)) => failure,
        None => return Some(Err(violation("an outcome without a result"))),
    };
    Some(Err(match failure.reason() {
        Reason::ModuleMissing => return None,
        Reason::Deadline => CallError::Deadline,
        Reason::OutOfMemory => CallError::OutOfMemory,
        Reason::MessageTooLarge => CallError::MessageTooLarge,
        Reason::Trap => CallError::Trap(failure.message),
        Reason::Abi => CallError::Abi(failure.message),
        Reason::Host => CallError::Host(failure.message),
        Reason::Instantiate => CallError::Instantiate(failure.message),
        Reason::Failed => CallError::Failed(failure.body),
        Reason::Overloaded => CallError::Instantiate("function runner overloaded".into()),
        Reason::Unspecified => violation("a failure without a reason"),
    }))
}

#[cfg(test)]
mod tests {
    use chunk_proto::runner::v1::Call;

    use super::*;

    fn call(op: &str, request: &[u8]) -> Kind {
        Kind::Call(Call { op: op.into(), request: request.to_vec() })
    }

    #[test]
    fn a_replayed_event_must_match_the_one_served() {
        let mut served = Served::new(1 << 20);
        served.records.push((digest(&call("read", b"ab")), Some((false, Bytes::from_static(b"reply")))));

        let replayed = served.replay(1, &digest(&call("read", b"ab")));
        assert!(matches!(replayed, Some(Ok(Some((false, body)))) if body == "reply"));
        for diverged in [call("read", b"ac"), call("reada", b"b"), call("write", b"ab")] {
            assert!(matches!(served.replay(1, &digest(&diverged)), Some(Err(CallError::Instantiate(_)))));
        }
        assert!(served.replay(2, &digest(&call("read", b"ab"))).is_none());
    }
}
