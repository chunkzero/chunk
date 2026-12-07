//! Each environment's share of the runner's instances, which every stream of that environment draws from.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError, Weak},
};

use tokio::sync::Semaphore;

pub(crate) struct Tenants {
    slots: usize,
    live: Mutex<HashMap<String, Weak<Semaphore>>>,
}

impl Tenants {
    pub fn new(slots: usize) -> Self {
        Self { slots, live: Mutex::default() }
    }

    /// The instance slots of `environment`, shared while any of its streams is open.
    pub fn slots(&self, environment: &str) -> Arc<Semaphore> {
        let mut live = self.live.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slots) = live.get(environment).and_then(Weak::upgrade) {
            return slots;
        }
        live.retain(|_, slots| slots.strong_count() > 0);
        let slots = Arc::new(Semaphore::new(self.slots));
        live.insert(environment.to_owned(), Arc::downgrade(&slots));
        slots
    }
}
