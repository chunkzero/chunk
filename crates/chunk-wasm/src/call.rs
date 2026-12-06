use std::{collections::VecDeque, time::Instant};

use wasmtime::{ResourceLimiter, Store, UpdateDeadline};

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
        if Instant::now() >= deadline {
            return Err(CallError::Deadline);
        }
        let module = &self.inner;
        let limit = module.shared.limits.message;
        if function.len() > limit || args.len() > limit {
            return Err(CallError::MessageTooLarge);
        }
        let state = State { host, deadline, pending: VecDeque::new(), output: None, limits: module.shared.limits };
        let mut store = Store::new(&module.shared.engine, state);
        store.limiter(|state| &mut state.limits);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(move |_| {
            if Instant::now() >= deadline { Err(Fault::Deadline.into()) } else { Ok(UpdateDeadline::Yield(1)) }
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
        store.data_mut().pending.extend([function.as_bytes().to_vec(), args.to_vec()]);
        let invoke = instance
            .get_typed_func::<(), f64>(&mut store, "chunk_invoke")
            .map_err(|error| CallError::Abi(error.to_string()))?;
        let status = invoke.call_async(&mut store, ()).await.map_err(|error| classify(&error, CallError::Trap))?;
        if Instant::now() >= deadline {
            return Err(CallError::Deadline);
        }
        finish(status, store.into_data().output)
    }
}

#[allow(clippy::float_cmp, reason = "statuses are exact small integers")]
fn finish(status: f64, output: Option<Vec<u8>>) -> Result<Vec<u8>, CallError> {
    if status == 0.0 {
        output.ok_or_else(|| CallError::Abi("chunk_invoke succeeded without chunk.output".into()))
    } else if status == 1.0 {
        Err(CallError::Failed(output.unwrap_or_default()))
    } else {
        Err(CallError::Abi(format!("chunk_invoke returned unknown status {status}")))
    }
}
