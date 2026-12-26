//! Initializes a module once, at build time, so that no call has to.

use std::{
    future::{Future, ready},
    time::{Duration, Instant},
};

use wasmtime::{Instance, Store, Val};
use wasmtime_wizer::{InstanceState, SnapshotVal, ValType, Wizer};

use crate::{CallError, Error, Host, Runtime, call::State};

/// Taking a snapshot failed.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotError {
    #[error(transparent)]
    Module(#[from] Error),
    /// The module's initialization failed.
    #[error(transparent)]
    Initialize(#[from] CallError),
}

impl<H: Host> Runtime<H> {
    /// Runs `wasm`'s `_initialize` and `chunk_init` exports and returns a module that starts in the state they leave:
    /// the same code without those exports, its memory and globals as they were. Its instances skip initialization, so
    /// whatever `host` answered then holds for every call.
    ///
    /// # Errors
    ///
    /// Fails when `wasm` does not load, changes its tables, or does not initialize within `time`, which excludes
    /// compiling it.
    pub async fn snapshot(&self, wasm: &[u8], host: H, time: Duration) -> Result<Vec<u8>, SnapshotError> {
        let mut wizer = Wizer::new();
        wizer.init_func("chunk_init");
        let unsupported = |error: wasmtime::Error| Error::Compile(format!("{error:#}"));
        let (context, instrumented) = wizer.instrument(wasm).map_err(unsupported)?;
        let module = self.load(&instrumented)?;
        let (store, instance) = module.initialized(host, Instant::now() + time).await?;
        Ok(wizer.snapshot(&context, &mut Initialized { store, instance }).await.map_err(unsupported)?)
    }
}

struct Initialized<H: Host> {
    store: Store<State<H>>,
    instance: Instance,
}

impl<H: Host> InstanceState for Initialized<H> {
    fn global_get(&mut self, name: &str, _: ValType) -> impl Future<Output = SnapshotVal> {
        let global = self.instance.get_global(&mut self.store, name).expect("instrumented global");
        ready(match global.get(&mut self.store) {
            Val::I32(value) => SnapshotVal::I32(value),
            Val::I64(value) => SnapshotVal::I64(value),
            Val::F32(bits) => SnapshotVal::F32(bits),
            Val::F64(bits) => SnapshotVal::F64(bits),
            Val::V128(value) => SnapshotVal::V128(value.as_u128()),
            _ => unreachable!("instrumenting refuses mutable reference globals"),
        })
    }

    fn memory_contents(&mut self, name: &str, contents: impl FnOnce(&[u8]) + Send) -> impl Future<Output = ()> {
        let memory = self.instance.get_memory(&mut self.store, name).expect("instrumented memory");
        contents(memory.data(&self.store));
        ready(())
    }
}
