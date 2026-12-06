use std::{
    cell::RefCell,
    future::Future,
    pin::Pin,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use deno_core::{OpState, op2};
use deno_error::JsErrorBox;
use serde::Deserialize;

use crate::{Cancellation, Json, Mode, model::bounds, transaction::Refusal};

/// A future an [`ActionHost`] returns, which any thread may poll.
pub type HostFuture<T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send>>;

/// Trusted per-invocation bridge. The host owns caller/deployment binding and
/// allocates a distinct transaction for every call, including concurrent calls.
pub trait ActionHost: Send + Sync + 'static {
    fn call(&self, sequence: u32, mode: Mode, function: String, arguments: Json) -> HostFuture<String>;

    fn fetch(&self, _sequence: u32, _request: crate::HttpRequest) -> HostFuture<crate::HttpOutcome> {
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
    Fetch { request: crate::HttpRequest },
    Platform { request: serde_json::Value },
    Query { function: String, arguments: serde_json::Value },
    Mutation { function: String, arguments: serde_json::Value },
}

/// One action's effect budget: 256 effects, eight pending at once, until its deadline or cancellation.
pub struct ActionScope {
    id: String,
    host: Arc<dyn ActionHost>,
    cancellation: Cancellation,
    deadline: Instant,
    calls: u32,
    pending: usize,
}

impl ActionScope {
    pub fn new(id: String, host: Arc<dyn ActionHost>, cancellation: Cancellation, duration: Duration) -> Self {
        Self { id, host, cancellation, deadline: Instant::now() + duration, calls: 0, pending: 0 }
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

    /// Admits `effect` and returns the future that performs it, which fails once the action expires. Call
    /// [`Self::settled`] once that future resolves or is dropped.
    /// # Errors
    /// Refuses an expired action and one with no effect budget left.
    pub fn admit(
        &mut self,
        effect: Effect,
    ) -> Result<impl Future<Output = Result<String, Refusal>> + Send + 'static, Refusal> {
        if self.cancellation.is_cancelled() || Instant::now() >= self.deadline {
            return Err(Refusal::Error("Action capability expired".into()));
        }
        if self.calls >= 256 || self.pending >= 8 {
            return Err(Refusal::Range("Action effect capacity reached"));
        }
        self.calls += 1;
        self.pending += 1;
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

    /// Ends one admitted effect.
    pub fn settled(&mut self) {
        self.pending -= 1;
    }
}

struct Pending(Rc<RefCell<OpState>>);
impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(scope) = self.0.borrow_mut().borrow_mut::<Option<ActionScope>>() {
            scope.settled();
        }
    }
}

#[op2]
#[string]
fn op_chunk_action_id(state: &mut OpState) -> Option<String> {
    state.borrow::<Option<ActionScope>>().as_ref().map(|scope| scope.id.clone())
}

#[op2]
#[string]
async fn op_chunk_action(state: Rc<RefCell<OpState>>, #[string] request: String) -> Result<String, JsErrorBox> {
    if request.len() > bounds::JSON_BYTES {
        return Err(JsErrorBox::range_error("Action effect input limit"));
    }
    let effect: Effect = serde_json::from_str(&request).map_err(JsErrorBox::from_err)?;
    let effect = {
        let mut state = state.borrow_mut();
        let scope = state
            .borrow_mut::<Option<ActionScope>>()
            .as_mut()
            .ok_or_else(|| JsErrorBox::generic("Action capability expired"))?;
        scope.admit(effect)?
    };
    let _pending = Pending(state);
    Ok(effect.await?)
}

/// The JSON object `ctx.env` reads during the current invocation.
pub(crate) struct Env(pub Json);

#[op2]
#[string]
fn op_chunk_env(state: &mut OpState) -> String {
    state.borrow::<Env>().0.as_str().to_owned()
}

#[op2]
#[string]
fn op_chunk_secret_names(state: &mut OpState) -> String {
    let names = state.borrow::<Option<ActionScope>>().as_ref().map(|scope| scope.host.secret_names());
    serde_json::to_string(&names.unwrap_or_default()).expect("string list")
}

#[op2]
#[string]
fn op_chunk_secret(state: &mut OpState, #[string] name: &str) -> Option<String> {
    state.borrow::<Option<ActionScope>>().as_ref().and_then(|scope| scope.host.secret(name))
}

deno_core::extension!(
    chunk_actions,
    ops = [op_chunk_action, op_chunk_action_id, op_chunk_env, op_chunk_secret_names, op_chunk_secret]
);

#[cfg(test)]
mod tests;
