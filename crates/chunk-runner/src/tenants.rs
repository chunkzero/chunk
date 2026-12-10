//! Each environment's share of the runner: its live instance slots for each class, which every stream of that
//! environment draws from, the streams it may open and the module bytes it may have loading.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use chunk_proto::runner::v1::Class;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// The module bytes one environment may have uploaded and not yet compiled, across its streams, and every compile
/// still running for it.
const LOAD_BYTES: usize = 2 * chunk_contract::MODULE_BYTES;

pub(crate) struct Tenant {
    transactions: Arc<Semaphore>,
    actions: Arc<Semaphore>,
    streams: Arc<Semaphore>,
    /// One permit per byte of an upload, held from its arrival until its compile ends or it is dropped unstarted.
    loads: Arc<Semaphore>,
}

/// A share of an environment's budget, which keeps the environment's budgets alive until it is released, so a new
/// stream can't start over with fresh ones while something is still charged to the old.
pub(crate) struct Charge {
    _permit: OwnedSemaphorePermit,
    _tenant: Arc<Tenant>,
}

impl Tenant {
    /// The environment's live slots for invocations of `class`.
    pub fn slots(&self, class: Class) -> &Arc<Semaphore> {
        if class == Class::Transaction { &self.transactions } else { &self.actions }
    }

    /// One of the environment's streams, if it has one free.
    pub fn stream(self: &Arc<Self>) -> Option<Charge> {
        let permit = self.streams.clone().try_acquire_owned().ok()?;
        Some(Charge { _permit: permit, _tenant: self.clone() })
    }

    /// `bytes` of the environment's upload budget, if it has them free.
    pub fn load(self: &Arc<Self>, bytes: u32) -> Option<Charge> {
        let permit = self.loads.clone().try_acquire_many_owned(bytes).ok()?;
        Some(Charge { _permit: permit, _tenant: self.clone() })
    }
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

    /// `environment`'s share, kept while a stream, invocation or upload charged to it is alive.
    pub fn get(&self, environment: &str) -> Arc<Tenant> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(tenant) = live.get(environment).and_then(Weak::upgrade) {
            return tenant;
        }
        live.retain(|_, tenant| tenant.strong_count() > 0);
        let tenant = Arc::new(Tenant {
            transactions: Arc::new(Semaphore::new(self.slots)),
            actions: Arc::new(Semaphore::new(self.slots)),
            streams: Arc::new(Semaphore::new(self.streams)),
            loads: Arc::new(Semaphore::new(LOAD_BYTES)),
        });
        live.insert(environment.to_owned(), Arc::downgrade(&tenant));
        tenant
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_environment_keeps_its_budgets_while_anything_is_charged_to_them() {
        let tenants = Tenants::new(1, 1);
        let upload = tenants.get("env").load(1).expect("an upload charge");
        let stream = tenants.get("env").stream().expect("a stream");

        assert!(tenants.get("env").stream().is_none());
        drop(stream);
        assert!(tenants.get("env").load(u32::try_from(LOAD_BYTES).unwrap()).is_none());
        drop(upload);
        assert!(tenants.get("env").load(u32::try_from(LOAD_BYTES).unwrap()).is_some());
    }
}
