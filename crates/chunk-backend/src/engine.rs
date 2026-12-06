//! Runs each deployment on the engine its code needs: V8 for a JavaScript bundle, chunk-wasm for a module.

mod guest;
mod wasm;

use std::{collections::BTreeMap, sync::Arc};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chunk_contract::{Deployment, RuntimeProfile};
use chunk_js::{
    ActionHost, ActionInvocation, Cancellation, DeploymentId, Execution, Invocation, Json, Limits, ReadHost,
};

use crate::{Error, Result};

pub(crate) use wasm::Runtime;

/// The code a deployment runs.
#[derive(Clone)]
pub(crate) enum Code {
    Js(String),
    Wasm(wasm::Module),
}

impl Code {
    /// `deployment`'s code. A module compiles in `runtime`, which starts on first use.
    pub fn of(deployment: &Deployment, runtime: &mut Option<Runtime>) -> Result<Self> {
        match deployment.runtime_profile {
            RuntimeProfile::TransactionalV1 => Ok(Self::Js(deployment.source.clone())),
            RuntimeProfile::WasmV1 => {
                let wasm = STANDARD.decode(&deployment.source).map_err(|_| Error::Invalid("module is not base64"))?;
                let runtime = match runtime {
                    Some(runtime) => runtime,
                    None => runtime.insert(wasm::runtime()?),
                };
                Ok(Self::Wasm(wasm::load(runtime, &wasm)?))
            }
        }
    }
}

struct Loaded {
    module: wasm::Module,
    limits: Limits,
    env: Json,
}

/// The deployments one engine thread has loaded, and what runs them.
pub(crate) struct Engine {
    js: chunk_js::Engine,
    wasm: BTreeMap<DeploymentId, Loaded>,
    executor: tokio::runtime::Runtime,
}

impl Engine {
    pub fn new() -> Result<Self> {
        Ok(Self {
            js: chunk_js::Engine::new()?,
            wasm: BTreeMap::new(),
            executor: tokio::runtime::Builder::new_current_thread().enable_time().build()?,
        })
    }

    /// Loads deployment `id`, whose queries and mutations read `env` as `ctx.env`.
    pub fn register(&mut self, id: DeploymentId, code: &Code, limits: Limits, env: Json) -> Result<()> {
        match code {
            Code::Js(source) => self.js.register_with_env(id, source.clone(), limits, env)?,
            Code::Wasm(module) => {
                if self.wasm.contains_key(&id) {
                    return Err(chunk_js::Error::Invalid("deployment already registered").into());
                }
                self.wasm.insert(id, Loaded { module: module.clone(), limits, env });
            }
        }
        Ok(())
    }

    /// Unloads deployment `id`, returning whether it was loaded.
    pub fn release(&mut self, id: &DeploymentId) -> bool {
        self.wasm.remove(id).is_some() || self.js.release(id)
    }

    /// Runs one query or mutation of deployment `id`, whose arguments and result may each hold `json_bytes` of JSON.
    pub fn execute(
        &mut self,
        id: &DeploymentId,
        invocation: Invocation,
        host: Box<dyn ReadHost + Send>,
        cancellation: &Cancellation,
        json_bytes: usize,
    ) -> std::result::Result<Execution, chunk_js::Error> {
        match self.wasm.get(id) {
            Some(loaded) => wasm::transaction(
                &self.executor,
                (&loaded.module, loaded.limits, &loaded.env),
                invocation,
                host,
                cancellation,
                json_bytes,
            ),
            None => self.js.execute_sized(id, invocation, host, cancellation, json_bytes),
        }
    }
}

/// Runs an action of deployment `id`, whose code is `code`, on an engine of its own. Call this on the action's worker
/// thread.
pub(crate) fn action(
    id: &DeploymentId,
    code: &Code,
    invocation: ActionInvocation,
    host: Arc<dyn ActionHost>,
    cancellation: &Cancellation,
) -> std::result::Result<Execution, chunk_js::Error> {
    match code {
        Code::Js(source) => {
            let mut engine = chunk_js::Engine::new()?;
            engine.register(id.clone(), source.clone(), Limits::default())?;
            engine.execute_action(id, invocation, host, cancellation)
        }
        Code::Wasm(module) => wasm::action(module, invocation, host, cancellation),
    }
}

#[cfg(test)]
mod tests;
