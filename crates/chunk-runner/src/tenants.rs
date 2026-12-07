//! Each environment's share of the runner: its instance slots, which every stream of that environment draws from, and
//! the streams it may open.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use tokio::sync::Semaphore;

pub(crate) struct Tenant {
    pub slots: Arc<Semaphore>,
    pub streams: Arc<Semaphore>,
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
        });
        live.insert(environment.to_owned(), Arc::downgrade(&tenant));
        tenant
    }
}
