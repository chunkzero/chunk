//! Runs deployments' modules, in process on chunk-wasm or on a function runner: queries and mutations on an engine
//! thread's resident deployments, and each action on its own worker thread.

mod actions;
mod guest;
mod http;
mod model;
mod remote;
pub(crate) mod transaction;
mod wasm;

use std::{collections::BTreeMap, sync::Arc};

pub(crate) use actions::{ActionHost, ActionInvocation, HostFuture};
pub(crate) use http::{HttpOutcome, HttpRequest};
pub(crate) use model::{
    Cancellation, Execution, IndexRows, Invocation, Key, Limits, Log, Mode, ReadHost, ScheduleIntent, Write,
};
pub use model::{DeploymentId, ExecutionError, Json};

use crate::Result;

/// Where a backend's modules run.
#[derive(Clone, Debug, Default)]
pub enum Executor {
    /// On the backend's own threads.
    #[default]
    InProcess,
    /// On the function runner at `endpoint`, which `credential` authenticates this environment to.
    Remote { endpoint: String, credential: String },
}

/// A deployment's module, ready to call.
#[derive(Clone)]
pub(crate) enum Code {
    Local(wasm::Module),
    Remote(remote::Module),
}

/// Readies deployments' modules to run where the backend's [`Executor`] says.
pub(crate) enum Loader {
    /// Compiles modules in a runtime that starts on first use, for this many calls at once.
    Local(Option<wasm::Runtime>, u32),
    Remote(Arc<remote::Client>),
}

impl Loader {
    /// `instances` is the most calls the backend runs at once.
    pub fn new(executor: &Executor, instances: usize) -> Result<Self> {
        Ok(match executor {
            Executor::InProcess => Self::Local(None, u32::try_from(instances).unwrap_or(u32::MAX)),
            Executor::Remote { endpoint, credential } => {
                Self::Remote(Arc::new(remote::Client::new(endpoint, credential)?))
            }
        })
    }

    /// Readies `module`. In process it compiles now. On a runner it loads now when `eager`, so a module that doesn't
    /// compile fails here, and otherwise on its first call. Call this outside any async context.
    pub fn load(&mut self, module: &[u8], eager: bool) -> Result<Code> {
        match self {
            Self::Local(runtime, instances) => {
                let runtime = match runtime {
                    Some(runtime) => runtime,
                    None => runtime.insert(wasm::runtime(*instances)?),
                };
                wasm::load(runtime, module).map(Code::Local)
            }
            Self::Remote(client) => {
                let code = remote::Module::new(client.clone(), module);
                if eager {
                    code.preload().map_err(ExecutionError::Thrown)?;
                }
                Ok(Code::Remote(code))
            }
        }
    }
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
