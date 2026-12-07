//! Each environment's share of the runner: its instance slots, which every stream of that environment draws from, the
//! streams it may open and the module bytes it may have loading.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use tokio::sync::Semaphore;

/// The module bytes one environment may have uploaded and not yet compiled, across its streams, and every compile
/// still running for it.
const LOAD_BYTES: usize = 2 * chunk_contract::MODULE_BYTES;

pub(crate) struct Tenant {
    pub slots: Arc<Semaphore>,
    pub streams: Arc<Semaphore>,
    /// One permit per byte of an upload, held from its arrival until its compile ends or it is dropped unstarted.
    pub loads: Arc<Semaphore>,
}

pub(crate) struct Tenants {
    slots: usize,
    streams: usize,
    live: Mutex<HashMap<String, Weak<Tenant>>>,
}

impl Tenants {
    pub fn new(slots: usize, streams: usize) -> Self {
        Self { slots, streams, live: Mutex::default() }
    }

    /// `environment`'s share, kept while any of its streams is open.
    pub fn get(&self, environment: &str) -> Arc<Tenant> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tenant) = live.get(environment).and_then(Weak::upgrade) {
            return tenant;
        }
        live.retain(|_, tenant| tenant.strong_count() > 0);
        let tenant = Arc::new(Tenant {
            slots: Arc::new(Semaphore::new(self.slots)),
            streams: Arc::new(Semaphore::new(self.streams)),
            loads: Arc::new(Semaphore::new(LOAD_BYTES)),
        });
        live.insert(environment.to_owned(), Arc::downgrade(&tenant));
        tenant
    }
}
