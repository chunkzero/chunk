//! Compiled modules, by the SHA-256 of their bytes, least recently used evicted first once their bytes pass the
//! cache's budget.

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytes::Bytes;
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use crate::{invocation::Forward, tenants::Charge};

pub(crate) type Module = chunk_wasm::Module<Forward>;
pub(crate) type Hash = [u8; 32];

struct Entry {
    module: Module,
    bytes: usize,
    used: u64,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Hash, Entry>,
    bytes: usize,
    clock: u64,
}

pub(crate) struct Modules {
    runtime: Arc<chunk_wasm::Runtime<Forward>>,
    cache: Mutex<Cache>,
    budget: usize,
    compiles: Arc<Semaphore>,
}

impl Modules {
    pub fn new(budget: usize, compiles: usize, instances: usize) -> io::Result<Self> {
        let config = chunk_wasm::Config {
            max_memory: chunk_contract::MODULE_MEMORY_BYTES,
            max_message_bytes: chunk_contract::MODULE_MESSAGE_BYTES,
            epoch_tick: Duration::from_millis(1),
            instances: Some(u32::try_from(instances).map_err(io::Error::other)?),
            ..chunk_wasm::Config::default()
        };
        let runtime = chunk_wasm::Runtime::new(&config).map_err(io::Error::other)?;
        Ok(Self {
            runtime: Arc::new(runtime),
            cache: Mutex::default(),
            budget,
            compiles: Arc::new(Semaphore::new(compiles)),
        })
    }

    /// The compiled module `hash`, if the cache holds it.
    pub fn get(&self, hash: &Hash) -> Option<Module> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.clock += 1;
        let clock = cache.clock;
        let entry = cache.entries.get_mut(hash)?;
        entry.used = clock;
        Some(entry.module.clone())
    }

    /// Compiles `wasm` unless the cache holds it. `charge` is the caller's claim on the upload, held until the compile
    /// ends: a caller that gives up while waiting for its turn releases it at once, but one whose compile has started
    /// keeps it, and its compile slot, until the compile finishes.
    /// # Errors
    /// Reports bytes whose hash isn't `hash`, and a module that doesn't compile or implement the ABI.
    pub async fn load(self: &Arc<Self>, hash: Hash, wasm: Bytes, charge: Charge) -> Result<(), String> {
        if <[u8; 32]>::from(Sha256::digest(&wasm)) != hash {
            return Err("module bytes don't match its hash".into());
        }
        if self.get(&hash).is_some() {
            return Ok(());
        }
        let slot = self.compiles.clone().acquire_owned().await.map_err(|_| "runner stopped".to_owned())?;
        let modules = self.clone();
        tokio::task::spawn_blocking(move || {
            let _held = (slot, charge);
            let module =
                modules.runtime.load(&wasm).map(|module| (module, wasm.len())).map_err(|error| error.to_string())?;
            modules.insert(hash, module);
            Ok(())
        })
        .await
        .map_err(|error| error.to_string())?
    }

    fn insert(&self, hash: Hash, (module, bytes): (Module, usize)) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        cache.clock += 1;
        let used = cache.clock;
        if let Some(previous) = cache.entries.insert(hash, Entry { module, bytes, used }) {
            cache.bytes -= previous.bytes;
        }
        cache.bytes += bytes;
        while cache.bytes > self.budget && cache.entries.len() > 1 {
            let oldest = cache.entries.iter().filter(|(key, _)| **key != hash).min_by_key(|(_, entry)| entry.used);
            let Some(oldest) = oldest.map(|(key, _)| *key) else { break };
            let evicted = cache.entries.remove(&oldest).expect("cached entry");
            cache.bytes -= evicted.bytes;
        }
    }
}
