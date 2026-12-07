use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError, Weak, mpsc},
    thread,
};

use sha2::{Digest, Sha256};
use wasmtime::{Engine, ExternType, InstancePre, Linker};

use crate::{
    Config, Error, Host, abi,
    call::{Limits, State},
    wasi,
};

/// An engine, its epoch ticker and the modules compiled for it.
pub struct Runtime<H: Host> {
    shared: Arc<Shared>,
    linker: Linker<State<H>>,
    modules: Mutex<HashMap<[u8; 32], Weak<ModuleInner<H>>>>,
}

/// A compiled module, ready to instantiate once per call. Clones share the
/// compiled code.
pub struct Module<H: Host> {
    pub(crate) inner: Arc<ModuleInner<H>>,
}

pub(crate) struct ModuleInner<H: Host> {
    pub(crate) shared: Arc<Shared>,
    pub(crate) pre: InstancePre<State<H>>,
    pub(crate) reactor: bool,
    pub(crate) init: bool,
    pub(crate) describe: bool,
    hash: [u8; 32],
}

/// Owned by the runtime and every module, so the epoch keeps advancing while
/// any call can still run.
pub(crate) struct Shared {
    pub(crate) engine: Engine,
    pub(crate) limits: Limits,
    _ticker: mpsc::Sender<()>,
}

impl<H: Host> Runtime<H> {
    /// Builds the engine and starts its epoch ticker thread.
    ///
    /// # Errors
    ///
    /// Fails when wasmtime rejects `config` or the thread cannot start.
    pub fn new(config: &Config) -> Result<Self, Error> {
        let engine = Engine::new(&config.engine()).map_err(|error| Error::Config(error.to_string()))?;
        let (ticker, stop) = mpsc::channel::<()>();
        let tick = config.epoch_tick;
        let epoch = engine.clone();
        thread::Builder::new()
            .name("chunk-wasm-epoch".into())
            .spawn(move || {
                while stop.recv_timeout(tick) == Err(mpsc::RecvTimeoutError::Timeout) {
                    epoch.increment_epoch();
                }
            })
            .map_err(|error| Error::Config(error.to_string()))?;
        let mut linker = Linker::new(&engine);
        abi::add_to_linker(&mut linker).map_err(|error| Error::Config(error.to_string()))?;
        wasi::add_to_linker(&mut linker).map_err(|error| Error::Config(error.to_string()))?;
        let limits = Limits {
            memory: config.max_memory,
            message: config.max_message_bytes,
            tables: config.max_tables as usize,
            table_elements: config.max_table_elements,
        };
        Ok(Self { shared: Arc::new(Shared { engine, limits, _ticker: ticker }), linker, modules: Mutex::default() })
    }

    /// Compiles `wasm`, or returns the live module with the same SHA-256.
    /// Compiling is CPU-bound and can take hundreds of milliseconds, so call
    /// this off the async executor.
    ///
    /// # Errors
    ///
    /// Fails when `wasm` does not compile or does not implement the ABI.
    pub fn load(&self, wasm: &[u8]) -> Result<Module<H>, Error> {
        let hash: [u8; 32] = Sha256::digest(wasm).into();
        if let Some(inner) = self.cached(&hash) {
            return Ok(Module { inner });
        }
        let module =
            wasmtime::Module::new(&self.shared.engine, wasm).map_err(|error| Error::Compile(error.to_string()))?;
        let Exports { reactor, init, describe } = check_exports(&module)?;
        let linker = self.link(&module)?;
        let pre = linker.instantiate_pre(&module).map_err(|error| Error::Abi(error.to_string()))?;
        let inner = Arc::new(ModuleInner { shared: self.shared.clone(), pre, reactor, init, describe, hash });
        let mut modules = self.modules.lock().unwrap_or_else(PoisonError::into_inner);
        modules.retain(|_, module| module.strong_count() > 0);
        if let Some(existing) = modules.get(&hash).and_then(Weak::upgrade) {
            return Ok(Module { inner: existing });
        }
        modules.insert(hash, Arc::downgrade(&inner));
        Ok(Module { inner })
    }

    fn cached(&self, hash: &[u8; 32]) -> Option<Arc<ModuleInner<H>>> {
        let modules = self.modules.lock().unwrap_or_else(PoisonError::into_inner);
        modules.get(hash).and_then(Weak::upgrade)
    }

    /// Checks imports against the ABI, denying preview 1 functions the shim
    /// leaves out.
    fn link(&self, module: &wasmtime::Module) -> Result<Linker<State<H>>, Error> {
        let mut linker = self.linker.clone();
        let mut denied = HashSet::new();
        for import in module.imports() {
            let (namespace, name) = (import.module(), import.name());
            let known = match namespace {
                abi::MODULE => abi::IMPORTS.contains(&name),
                wasi::MODULE if wasi::IMPORTS.contains(&name) => true,
                wasi::MODULE => match import.ty() {
                    ExternType::Func(_) if denied.contains(name) => true,
                    ExternType::Func(ty) => {
                        let errno = wasi::deny(&mut linker, name, ty).map_err(|error| Error::Abi(error.to_string()))?;
                        if errno {
                            denied.insert(name);
                        }
                        errno
                    }
                    _ => false,
                },
                _ => false,
            };
            if !known {
                return Err(Error::Abi(format!("unsupported import {namespace}.{name}")));
            }
        }
        Ok(linker)
    }
}

/// Which optional exports a module has.
struct Exports {
    reactor: bool,
    init: bool,
    describe: bool,
}

/// Validates the exports the runtime calls and reports which optional ones the
/// module has.
fn check_exports(module: &wasmtime::Module) -> Result<Exports, Error> {
    match module.get_export("memory") {
        Some(ExternType::Memory(memory)) if !memory.is_64() && !memory.is_shared() => {}
        _ => return Err(Error::Abi("missing a 32-bit `memory` export".into())),
    }
    let signature = |name| match module.get_export(name) {
        Some(ExternType::Func(ty)) => Some((ty.params().collect::<Vec<_>>(), ty.results().collect::<Vec<_>>())),
        _ => None,
    };
    let status = |name| match signature(name) {
        None => Ok(false),
        Some((params, results)) if params.is_empty() && matches!(results[..], [wasmtime::ValType::F64]) => Ok(true),
        Some(_) => Err(Error::Abi(format!("`{name}` must be () -> f64"))),
    };
    if !status("chunk_invoke")? {
        return Err(Error::Abi("missing a `chunk_invoke: () -> f64` export".into()));
    }
    let optional = |name| match signature(name) {
        None => Ok(false),
        Some((params, results)) if params.is_empty() && results.is_empty() => Ok(true),
        Some(_) => Err(Error::Abi(format!("`{name}` must be () -> ()"))),
    };
    Ok(Exports {
        reactor: optional("_initialize")?,
        init: optional("chunk_init")?,
        describe: status("chunk_describe")?,
    })
}

impl<H: Host> Module<H> {
    /// SHA-256 of the module's wasm bytes.
    #[must_use]
    pub fn hash(&self) -> [u8; 32] {
        self.inner.hash
    }
}

impl<H: Host> Clone for Module<H> {
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}
