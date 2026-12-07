//! Runs deployments' modules on chunk-wasm: queries and mutations on an engine thread's resident deployments, and
//! each action on its own worker thread.

mod actions;
mod guest;
mod http;
mod model;
pub(crate) mod transaction;
mod wasm;

use std::{collections::BTreeMap, sync::Arc};

use chunk_contract::Deployment;

pub(crate) use actions::{ActionHost, ActionInvocation, HostFuture};
pub(crate) use http::{HttpOutcome, HttpRequest};
pub(crate) use model::{
    Cancellation, Execution, IndexRows, Invocation, Key, Limits, Log, Mode, ReadHost, ScheduleIntent, Write,
};
pub use model::{DeploymentId, ExecutionError, Json};
pub(crate) use wasm::Runtime;

use crate::Result;

/// A deployment's compiled module.
pub(crate) type Code = wasm::Module;

/// Compiles `deployment`'s module in `runtime`, which starts on first use.
pub(crate) fn load(deployment: &Deployment, runtime: &mut Option<Runtime>) -> Result<Code> {
    compile(&deployment.module, runtime)
}

/// Compiles `module` in `runtime`, which starts on first use.
pub(crate) fn compile(module: &[u8], runtime: &mut Option<Runtime>) -> Result<Code> {
    let runtime = match runtime {
        Some(runtime) => runtime,
        None => runtime.insert(wasm::runtime()?),
    };
    wasm::load(runtime, module)
}

struct Loaded {
    code: Code,
    limits: Limits,
    env: Json,
}

/// The deployments one engine thread has loaded, and the executor their calls run on.
pub(crate) struct Engine {
    loaded: BTreeMap<DeploymentId, Loaded>,
    executor: tokio::runtime::Runtime,
}

impl Engine {
    pub fn new() -> Result<Self> {
        Ok(Self {
            loaded: BTreeMap::new(),
            executor: tokio::runtime::Builder::new_current_thread().enable_time().build()?,
        })
    }

    /// Loads deployment `id`, whose queries and mutations read `env` as `ctx.env`.
    pub fn register(&mut self, id: DeploymentId, code: &Code, limits: Limits, env: Json) -> Result<()> {
        if self.loaded.contains_key(&id) {
            return Err(ExecutionError::Invalid("deployment already registered").into());
        }
        self.loaded.insert(id, Loaded { code: code.clone(), limits, env });
        Ok(())
    }

    /// Unloads deployment `id`, returning whether it was loaded.
    pub fn release(&mut self, id: &DeploymentId) -> bool {
        self.loaded.remove(id).is_some()
    }

    /// Runs one query or mutation of deployment `id`, whose arguments and result may each hold `json_bytes` of JSON.
    pub fn execute(
        &mut self,
        id: &DeploymentId,
        invocation: Invocation,
        host: Box<dyn ReadHost + Send>,
        cancellation: &Cancellation,
        json_bytes: usize,
    ) -> std::result::Result<Execution, ExecutionError> {
        let loaded = self.loaded.get(id).ok_or(ExecutionError::UnknownDeployment)?;
        wasm::transaction(
            &self.executor,
            (&loaded.code, loaded.limits, &loaded.env),
            invocation,
            host,
            cancellation,
            json_bytes,
        )
    }
}

/// Runs an action of the deployment whose module is `code`. Call this on the action's worker thread.
pub(crate) fn action(
    code: &Code,
    invocation: ActionInvocation,
    host: Arc<dyn ActionHost>,
    cancellation: &Cancellation,
) -> std::result::Result<Execution, ExecutionError> {
    wasm::action(code, invocation, host, cancellation)
}

#[cfg(test)]
mod tests;
