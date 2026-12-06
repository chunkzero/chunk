//! What actions reach beyond their deployment, and the budget their effects run within.

use std::{
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::Deserialize;

use super::{
    Cancellation, Json, Mode,
    http::{HttpOutcome, HttpRequest},
    model::bounds,
    transaction::Refusal,
};

/// A future an [`ActionHost`] returns, which any thread may poll.
pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send>>;

/// Trusted per-invocation bridge. The host owns caller/deployment binding and
/// allocates a distinct transaction for every call, including concurrent calls.
pub trait ActionHost: Send + Sync + 'static {
    fn call(&self, sequence: u32, mode: Mode, function: String, arguments: Json) -> HostFuture<String>;

    fn fetch(&self, _sequence: u32, _request: HttpRequest) -> HostFuture<HttpOutcome> {
        Box::pin(async { Err("HTTP effects unavailable".into()) })
    }

    /// The names of the secrets the invocation may read through `ctx.env`.
    fn secret_names(&self) -> Vec<String> {
        Vec::new()
    }

    /// The value of secret `name`, copied into the guest only when the action reads it.
    fn secret(&self, _name: &str) -> Option<String> {
        None
    }

    fn platform(&self, _sequence: u32, _request: Json) -> HostFuture<String> {
        Box::pin(async { Err("Platform effects unavailable".into()) })
    }
}

pub struct ActionInvocation {
    pub id: String,
    pub export: String,
    pub arguments: Json,
    pub caller: Json,
    pub timestamp: i64,
    pub seed: u64,
    pub deadline: Instant,
    /// The JSON object of variables `ctx.env` reads, with string values. Secrets come from the host on demand.
    pub env: Json,
}

/// What an action asks its host to do.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Effect {
    Sleep { milliseconds: u64 },
    Fetch { request: HttpRequest },
    Platform { request: serde_json::Value },
    Query { function: String, arguments: serde_json::Value },
    Mutation { function: String, arguments: serde_json::Value },
}

/// One action's effect budget: 256 effects, until its deadline or cancellation. Its guest waits for each effect.
pub struct ActionScope {
    id: String,
    host: Arc<dyn ActionHost>,
    cancellation: Cancellation,
    deadline: Instant,
    calls: u32,
}

impl ActionScope {
    pub fn new(id: String, host: Arc<dyn ActionHost>, cancellation: Cancellation, duration: Duration) -> Self {
        Self { id, host, cancellation, deadline: Instant::now() + duration, calls: 0 }
    }

    /// The action's invocation ID.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    #[must_use]
    pub fn host(&self) -> &dyn ActionHost {
        &*self.host
    }

    /// Admits `effect` and returns the future that performs it, which fails once the action expires.
    /// # Errors
    /// Refuses an expired action and one with no effect budget left.
    pub fn admit(
        &mut self,
        effect: Effect,
    ) -> Result<impl Future<Output = Result<String, Refusal>> + Send + 'static, Refusal> {
        if self.cancellation.is_cancelled() || Instant::now() >= self.deadline {
            return Err(Refusal::Error("Action capability expired".into()));
        }
        if self.calls >= 256 {
            return Err(Refusal::Range("Action effect capacity reached"));
        }
        self.calls += 1;
        let (host, sequence, cancellation, deadline) =
            (self.host.clone(), self.calls, self.cancellation.clone(), self.deadline);
        Ok(async move {
            let effect = async {
                match effect {
                    Effect::Fetch { request } => serde_json::to_string(&host.fetch(sequence, request).await?)
                        .map_err(|_| "Invalid HTTP outcome".into()),
                    Effect::Platform { request } => host.platform(sequence, request.into()).await,
                    Effect::Sleep { milliseconds } => {
                        if milliseconds > 30_000 {
                            return Err("Action sleep exceeds duration limit".into());
                        }
                        tokio::time::sleep(Duration::from_millis(milliseconds)).await;
                        Ok("null".into())
                    }
                    Effect::Query { function, arguments } => {
                        host.call(sequence, Mode::Query, function, arguments.into()).await
                    }
                    Effect::Mutation { function, arguments } => {
                        host.call(sequence, Mode::Mutation, function, arguments.into()).await
                    }
                }
            };
            tokio::select! {
                biased;
                () = cancellation.expired(deadline) => {
                    Err(Refusal::Error("Action capability expired; accepted effects may have completed".into()))
                }
                result = effect => {
                    let result: String = result?;
                    if result.len() > bounds::JSON_BYTES {
                        return Err(Refusal::Range("Action effect result limit"));
                    }
                    Ok(result)
                }
            }
        })
    }
}
