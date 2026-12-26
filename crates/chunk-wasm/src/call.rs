use std::{collections::VecDeque, time::Instant};

use wasmtime::{Instance, ResourceLimiter, Store, UpdateDeadline};

use crate::{
    CallError, Host, Module,
    error::{Fault, classify},
};

/// Per-call store data.
pub(crate) struct State<H> {
    pub(crate) host: H,
    pub(crate) deadline: Instant,
    /// Messages waiting for `chunk.read`, oldest first.
    pub(crate) pending: VecDeque<Vec<u8>>,
    pub(crate) output: Option<Vec<u8>>,
    pub(crate) limits: Limits,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) memory: usize,
    pub(crate) message: usize,
    pub(crate) tables: usize,
    pub(crate) table_elements: usize,
}

impl ResourceLimiter for Limits {
    fn memory_growing(&mut self, _current: usize, desired: usize, _maximum: Option<usize>) -> wasmtime::Result<bool> {
        if desired > self.memory {
            return Err(Fault::OutOfMemory.into());
        }
        Ok(true)
    }

    fn table_growing(&mut self, _current: usize, desired: usize, _maximum: Option<usize>) -> wasmtime::Result<bool> {
        if desired > self.table_elements {
            return Err(Fault::OutOfMemory.into());
        }
        Ok(true)
    }

    fn instances(&self) -> usize {
        1
    }

    fn memories(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        self.tables
    }
}

impl<H: Host> Module<H> {
    /// Runs `function` in a fresh instance with JSON `args`, returning the
    /// guest's JSON result.
    ///
    /// The call fails with [`CallError::Deadline`] once `deadline` passes,
    /// whether the guest is running or parked on a host future. Dropping the
    /// returned future cancels the call.
    ///
    /// # Errors
    ///
    /// Returns which way the call failed; see [`CallError`].
    pub async fn call(&self, host: H, function: &str, args: &[u8], deadline: Instant) -> Result<Vec<u8>, CallError> {
        let limit = self.inner.shared.limits.message;
        if function.len() > limit || args.len() > limit {
            return Err(CallError::MessageTooLarge);
        }
        self.run(host, "chunk_invoke", [function.as_bytes().to_vec(), args.to_vec()], deadline).await
    }

    /// Runs the module's `chunk_describe` export in a fresh instance, returning
    /// its output. Builds call this once to read what a module declares.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`CallError::Abi`] when the module has no
    /// `chunk_describe`.
    pub async fn describe(&self, host: H, deadline: Instant) -> Result<Vec<u8>, CallError> {
        if !self.inner.describe {
            return Err(CallError::Abi("the module exports no chunk_describe".into()));
        }
        self.run(host, "chunk_describe", [], deadline).await
    }

    /// Instantiates the module and runs its `_initialize` and `chunk_init` exports, if any.
    pub(crate) async fn initialized(
        &self,
        host: H,
        deadline: Instant,
    ) -> Result<(Store<State<H>>, Instance), CallError> {
        if Instant::now() >= deadline {
            return Err(CallError::Deadline);
        }
        let module = &self.inner;
        let state = State { host, deadline, pending: VecDeque::new(), output: None, limits: module.shared.limits };
        let mut store = Store::new(&module.shared.engine, state);
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |mut store| {
            if Instant::now() >= deadline {
                return Err(Fault::Deadline.into());
            }
            Ok(match store.data_mut().host.preempt() {
                Some(wait) => UpdateDeadline::YieldCustom(1, wait),
                None => UpdateDeadline::Yield(1),
            })
        });

        let instance =
            module.pre.instantiate_async(&mut store).await.map_err(|error| classify(&error, CallError::Instantiate))?;
        if module.reactor {
            let initialize = instance
                .get_typed_func::<(), ()>(&mut store, "_initialize")
                .map_err(|error| CallError::Abi(error.to_string()))?;
            initialize.call_async(&mut store, ()).await.map_err(|error| classify(&error, CallError::Trap))?;
        }
        if module.init {
            let init = instance
                .get_typed_func::<(), ()>(&mut store, "chunk_init")
                .map_err(|error| CallError::Abi(error.to_string()))?;
            init.call_async(&mut store, ()).await.map_err(|error| classify(&error, CallError::Trap))?;
        }
        if !store.data().pending.is_empty() {
            return Err(CallError::Abi("initialization left a message unread".into()));
        }
        Ok((store, instance))
    }

    /// Instantiates the module, initializes it, queues `inputs` and calls
    /// `export`, a `() -> f64` that reports through `chunk.output`.
    async fn run<const N: usize>(
        &self,
        host: H,
        export: &str,
        inputs: [Vec<u8>; N],
        deadline: Instant,
    ) -> Result<Vec<u8>, CallError> {
        let (mut store, instance) = self.initialized(host, deadline).await?;
        store.data_mut().host.started();
        store.data_mut().pending.extend(inputs);
        let function = instance
            .get_typed_func::<(), f64>(&mut store, export)
            .map_err(|error| CallError::Abi(error.to_string()))?;
        let status = function.call_async(&mut store, ()).await.map_err(|error| classify(&error, CallError::Trap))?;
        if Instant::now() >= deadline {
            return Err(CallError::Deadline);
        }
        finish(export, status, store.into_data().output)
    }
}

#[allow(clippy::float_cmp, reason = "statuses are exact small integers")]
fn finish(export: &str, status: f64, output: Option<Vec<u8>>) -> Result<Vec<u8>, CallError> {
    if status == 0.0 {
        output.ok_or_else(|| CallError::Abi(format!("{export} succeeded without chunk.output")))
    } else if status == 1.0 {
        Err(CallError::Failed(output.unwrap_or_default()))
    } else {
        Err(CallError::Abi(format!("{export} returned unknown status {status}")))
    }
}
