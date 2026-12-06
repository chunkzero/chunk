//! The startup caches hosts reported, by deployment, app and profile, which later launches of them start from. Kept in
//! memory; the host's provider stores the caches themselves.

use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

use crate::{StartupCache, state::HostState};

#[derive(Default)]
pub(crate) struct StartupCaches(Mutex<BTreeMap<(String, String, String), StartupCache>>);

impl StartupCaches {
    /// The cache the latest report for `host`'s deployment, app and profile named.
    pub fn get(&self, host: &HostState) -> Option<StartupCache> {
        self.lock().get(&key(host)).cloned()
    }

    /// Records `cache`, reported by one of `host`'s runtimes, for later launches like it.
    pub fn record(&self, host: &HostState, cache: StartupCache) {
        self.lock().insert(key(host), cache);
    }

    /// Forgets the caches of deployments `known` rejects.
    pub fn retain(&self, known: impl Fn(&str) -> bool) {
        self.lock().retain(|(deployment, _, _), _| known(deployment));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(String, String, String), StartupCache>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn key(host: &HostState) -> (String, String, String) {
    (host.release.clone(), host.app.clone(), host.profile.clone())
}
