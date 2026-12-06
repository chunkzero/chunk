//! Warm pools: for each session type of the current release that declares `warm` hosts, idle hosts launched ahead of
//! demand, so placement takes a ready host instead of waiting for a launch. Placement takes a pool's host with
//! [`take`]. The capacity executor's pool pass, [`tend`], launches replacements and stops the warm hosts nothing keeps,
//! and the one-session hosts whose session ended.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, PoisonError},
};

use crate::{
    Control, Release, Result,
    capacity::stop,
    state::{Capacity, HostState, State},
};

/// The longest a pool waits to launch again after its hosts failed.
const MAX_BACKOFF_MS: u64 = 60_000;

/// What `release` declares for `session_type`: how many warm hosts its pool keeps, and whether each of its sessions
/// runs on a host of its own.
pub(crate) fn declared(release: &Release, session_type: &str) -> (u16, bool) {
    session_type
        .split_once('/')
        .and_then(|(app, implementation)| release.apps.get(app)?.sessions.get(implementation))
        .map_or((0, false), |session| (session.warm, session.one_session))
}

/// Takes a warm host of `session_type`'s pool in release `name` that runs `profile`, a ready one first, for
/// placement's new session.
pub(crate) fn take(
    state: &mut State,
    name: &str,
    session_type: &str,
    profile: &str,
    unavailable: &BTreeSet<String>,
) -> Option<String> {
    let id = state
        .hosts
        .iter()
        .filter(|(id, host)| {
            host.warm.as_deref() == Some(session_type)
                && host.release == name
                && host.profile == profile
                && !host.retired
                && !unavailable.contains(*id)
        })
        .min_by_key(|(_, host)| host.capacity != Capacity::Ready)
        .map(|(id, _)| id.clone())?;
    state.hosts.get_mut(&id)?.warm = None;
    Some(id)
}

/// Stops one warm host of release `name`, a launching one first, so placement can launch the host it needs within
/// the release's process limit. Returns whether it stopped one.
pub(crate) fn evict(state: &mut State, name: &str) -> bool {
    let Some(id) = state
        .hosts
        .iter()
        .filter(|(_, host)| host.release == name && host.warm.is_some() && !host.retired)
        .min_by_key(|(_, host)| host.capacity == Capacity::Ready)
        .map(|(id, _)| id.clone())
    else {
        return false;
    };
    stop(state, &id, None);
    true
}

/// One pool pass. Stops the taken one-session hosts that no longer run an unfinished session, and the warm hosts no
/// pool keeps: those of a release that isn't current, those beyond their pool's size, launching ones first, and every
/// one while the current release's pools are dormant. When `launch`, requests the hosts each pool lacks within the
/// release's process limit, except for pools `waiting` holds back.
pub(crate) fn tend(state: &mut State, now: u64, launch: bool, waiting: impl Fn(&str, &str) -> bool) {
    stop_ended(state);
    let current = state.current.clone().and_then(|name| {
        let release = state.releases.get(&name).filter(|release| !release.retired)?.release.clone();
        Some((name, release))
    });
    let mut targets = BTreeMap::new();
    if let Some((name, release)) = &current
        && !dormant(state, name, release, now)
    {
        targets.extend(
            release
                .session_types
                .keys()
                .map(|session_type| (session_type.clone(), declared(release, session_type).0))
                .filter(|(_, size)| *size > 0),
        );
    }
    let mut warm: Vec<_> = state
        .hosts
        .iter()
        .filter_map(|(id, host)| Some((host.capacity != Capacity::Ready, id, host.warm.as_ref()?, host)))
        .filter(|(_, _, _, host)| !host.retired)
        .map(|(launching, id, session_type, host)| (launching, id.clone(), session_type.clone(), host.release.clone()))
        .collect();
    warm.sort();
    let mut kept = BTreeMap::<String, u16>::new();
    let mut surplus = Vec::new();
    for (_, id, session_type, release) in warm {
        let current = current.as_ref().is_some_and(|(name, _)| *name == release);
        let target = targets.get(&session_type).copied().filter(|_| current).unwrap_or(0);
        let count = kept.entry(session_type).or_default();
        if *count < target {
            *count += 1;
        } else {
            surplus.push(id);
        }
    }
    for id in surplus {
        stop(state, &id, None);
    }
    let Some((name, release)) = current.filter(|_| launch) else {
        return;
    };
    let mut running = state.hosts.values().filter(|host| !host.retired && host.release == name).count();
    for (session_type, size) in targets {
        let Some(spec) = release.session_types.get(&session_type).filter(|_| !waiting(&name, &session_type)) else {
            continue;
        };
        for _ in kept.get(&session_type).copied().unwrap_or(0)..size {
            if running >= usize::from(release.max_processes) {
                return;
            }
            let host = HostState {
                warm: Some(session_type.clone()),
                one_session: declared(&release, &session_type).1,
                ..HostState::requested(&name, &spec.app, &spec.machine_profile)
            };
            state.hosts.insert(uuid::Uuid::new_v4().to_string(), host);
            running += 1;
        }
    }
}

/// Stops each taken one-session host that no longer runs an unfinished session.
fn stop_ended(state: &mut State) {
    let running: BTreeSet<_> =
        state.sessions.values().filter(|session| !session.finished).map(|session| session.host.as_str()).collect();
    let ended: Vec<_> = state
        .hosts
        .iter()
        .filter(|(id, host)| host.one_session && host.warm.is_none() && !host.retired && !running.contains(id.as_str()))
        .map(|(id, _)| id.clone())
        .collect();
    for id in ended {
        stop(state, &id, None);
    }
}

/// Records whether release `name`'s hosts run an unfinished session, and returns whether its pools are dormant: none
/// has for its idle timeout. A zero timeout keeps pools full.
fn dormant(state: &mut State, name: &str, release: &Release, now: u64) -> bool {
    let busy = state
        .sessions
        .values()
        .any(|session| !session.finished && state.hosts.get(&session.host).is_some_and(|host| host.release == name));
    let Some(recorded) = state.releases.get(name).map(|release| release.idle_since_ms) else {
        return true;
    };
    let since = if busy { None } else { Some(recorded.unwrap_or(now)) };
    if since != recorded
        && let Some(row) = state.releases.get_mut(name)
    {
        row.idle_since_ms = since;
    }
    let timeout = u64::from(release.idle_node_timeout_seconds) * 1000;
    timeout != 0 && since.is_some_and(|since| now.saturating_sub(since) >= timeout)
}

/// Each pool's recent launch failures, by deployment and session type, which hold its next launch back. Kept in
/// memory, so a restart retries at once.
#[derive(Default)]
pub(crate) struct Backoff(Mutex<BTreeMap<(String, String), Failures>>);

#[derive(Default)]
struct Failures {
    count: u32,
    until_ms: u64,
}

impl Backoff {
    /// Records that warm `host` failed at `now`, holding its pool back for a second, doubling with each failure in a
    /// row up to a minute.
    pub fn failed(&self, host: &HostState, now: u64) {
        let Some(session_type) = &host.warm else {
            return;
        };
        let mut pools = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let failures = pools.entry((host.release.clone(), session_type.clone())).or_default();
        failures.count = failures.count.saturating_add(1);
        failures.until_ms = now + (1000 << (failures.count - 1).min(6)).min(MAX_BACKOFF_MS);
    }

    /// Forgets the failures of warm `host`'s pool once one of its hosts became ready.
    pub fn ready(&self, host: &HostState) {
        if let Some(session_type) = &host.warm {
            self.0.lock().unwrap_or_else(PoisonError::into_inner).remove(&(host.release.clone(), session_type.clone()));
        }
    }

    /// Forgets the failures of deployments `known` rejects.
    pub fn retain(&self, known: impl Fn(&str) -> bool) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).retain(|(deployment, _), _| known(deployment));
    }

    fn waiting(&self, deployment: &str, session_type: &str, now: u64) -> bool {
        let pools = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pools.get(&(deployment.to_owned(), session_type.to_owned())).is_some_and(|failures| now < failures.until_ms)
    }
}

impl Control {
    /// Runs one pool pass in one commit, once recovery has fenced surviving JVMs. It launches nothing while control
    /// drains.
    pub(crate) fn tend_pools(&self) -> Result<()> {
        if !self.recovery.open()? {
            return Ok(());
        }
        let now = crate::now_ms();
        self.update(|state| {
            let launch = !self.draining.load(std::sync::atomic::Ordering::Acquire);
            tend(state, now, launch, |deployment, session_type| self.backoff.waiting(deployment, session_type, now));
            Ok(())
        })
    }
}
