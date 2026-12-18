//! The server-list statuses a gateway answered, for management to keep: gateways answer an environment's pings with
//! them while it sleeps.
// Without a protocol version there is no gateway to record anything.
#![cfg_attr(not(feature = "mc-26-2"), allow(dead_code))]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use serde_json::{Value, json};

/// The largest status kept: the protocol's limit, which leaves room for the largest server icon.
const MAX_STATUS_BYTES: usize = 32_767;
/// Statuses waiting to be taken, and statuses remembered as reported, before more are dropped or forgotten.
const MAX_PENDING: usize = 1024;
const MAX_REPORTED: usize = 4096;

#[derive(Default)]
pub struct Reports(Mutex<State>);

#[derive(Default)]
struct State {
    /// Statuses not yet taken, by environment and hostname.
    pending: HashMap<(String, String), String>,
    /// The last status taken or pending for each environment and hostname, so an unchanged one isn't reported again.
    reported: HashMap<(String, String), String>,
}

/// The status a gateway answered for one of an environment's hostnames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    pub environment: String,
    /// Normalised.
    pub hostname: String,
    /// The status JSON as a sleeping environment shows it: no one online and no player sample.
    pub json: String,
}

impl Reports {
    /// Takes the statuses that changed since the last call.
    #[must_use]
    pub fn take(&self) -> Vec<Status> {
        let mut statuses: Vec<_> = self
            .lock()
            .pending
            .drain()
            .map(|((environment, hostname), json)| Status { environment, hostname, json })
            .collect();
        statuses.sort_unstable_by(|a, b| (&a.environment, &a.hostname).cmp(&(&b.environment, &b.hostname)));
        statuses
    }

    /// Forgets that `statuses` were reported, as when management didn't take them, so they are reported again.
    pub fn forget(&self, statuses: &[Status]) {
        let mut state = self.lock();
        for status in statuses {
            state.reported.remove(&(status.environment.clone(), status.hostname.clone()));
        }
    }

    /// Keeps `status`, answered for `environment`'s `host`, unless it is unchanged or too large.
    pub(crate) fn ping(&self, environment: &str, host: &str, status: &str) {
        let host = crate::normalize(host);
        let Some(status) = asleep(status).filter(|status| !host.is_empty() && status.len() <= MAX_STATUS_BYTES) else {
            return;
        };
        let key = (environment.to_owned(), host);
        let mut state = self.lock();
        if state.reported.get(&key) == Some(&status)
            || (state.pending.len() >= MAX_PENDING && !state.pending.contains_key(&key))
        {
            return;
        }
        if state.reported.len() >= MAX_REPORTED {
            state.reported.clear();
        }
        state.reported.insert(key.clone(), status.clone());
        state.pending.insert(key, status);
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Where the statuses answered for one environment are kept.
#[derive(Clone, Default)]
pub(crate) struct Reporter {
    reports: Arc<Reports>,
    environment: Arc<str>,
}

impl Reporter {
    pub(crate) fn new(reports: Arc<Reports>, environment: &str) -> Self {
        Self { reports, environment: environment.into() }
    }

    /// Keeps `status`, answered for `host`.
    pub(crate) fn ping(&self, host: &str, status: &str) {
        self.reports.ping(&self.environment, host, status);
    }
}

/// `status` with no one online and no player sample, or `None` unless it is a JSON object.
pub(crate) fn asleep(status: &str) -> Option<String> {
    let mut status = serde_json::from_str::<Value>(status).ok()?;
    let players = status.as_object_mut()?.entry("players").or_insert_with(|| json!({ "max": 0 }));
    let players = players.as_object_mut()?;
    players.insert("online".into(), 0.into());
    players.remove("sample");
    Some(status.to_string())
}

#[cfg(test)]
mod tests {
    use chunk_contract::{FAVICON_PREFIX, MAX_ICON_BYTES};

    use super::*;

    #[test]
    fn hands_out_each_changed_status_once_in_its_sleeping_form() {
        let reports = Reports::default();
        let icon = format!("{FAVICON_PREFIX}{}", "A".repeat(MAX_ICON_BYTES.div_ceil(3) * 4));
        let online =
            json!({ "players": { "max": 20, "online": 3, "sample": [] }, "description": "Lobby", "favicon": icon });
        reports.ping("env_a", "Play.Example.com.\0FML3\0", &online.to_string());
        reports.ping("env_a", "big.example.com", &format!("{{\"x\":\"{}\"}}", "x".repeat(MAX_STATUS_BYTES)));
        let taken = reports.take();
        assert_eq!(taken.len(), 1);
        assert_eq!((taken[0].environment.as_str(), taken[0].hostname.as_str()), ("env_a", "play.example.com"));
        let json: Value = serde_json::from_str(&taken[0].json).unwrap();
        assert_eq!(json["players"], json!({ "max": 20, "online": 0 }));
        assert_eq!(json["favicon"], icon);

        let more_online = json!({ "players": { "max": 20, "online": 5 }, "description": "Lobby", "favicon": icon });
        reports.ping("env_a", "play.example.com", &more_online.to_string());
        assert!(reports.take().is_empty(), "unchanged once asleep");
        reports.forget(&taken);
        reports.ping("env_a", "play.example.com", &more_online.to_string());
        assert_eq!(reports.take().len(), 1, "reported again once forgotten");
    }
}
