//! Admission: which requested hosts the capacity executor may launch. A host is admitted in a commit before its first
//! launch call, while its release has a free process: one not held by an admitted host whose runtime isn't released.
//! Hosts players wait on are admitted before warm pool hosts. A host never admitted runs no runtime, so once recovery
//! has found no surviving JVM for it, one that nothing needs any more is released in the same commit, with the claims
//! still on it. `max_processes` bounds admissions: a host retired while holding players is outside the bound until its
//! process exits, so live JVMs can exceed the limit during a drain.

use std::collections::{BTreeMap, BTreeSet};

use crate::{
    Control, Result,
    capacity::released,
    state::{Capacity, Claim, HostState, Phase, State},
};

/// The hosts whose sessions hold an open claim `holds` accepts.
fn claimed(state: &State, holds: impl Fn(&Claim) -> bool) -> BTreeSet<String> {
    let open = state.claims.values().filter(|claim| claim.phase != Phase::Released && holds(claim));
    open.filter_map(|claim| Some(state.sessions.get(&claim.session)?.host.clone())).collect()
}

/// Whether `host` holds, or will once admitted, one of its release's processes: its runtime isn't released, and it
/// isn't a retired host whose players still drain, which gives way to the hosts replacing it.
fn holds_process(players: &BTreeSet<String>, id: &str, host: &HostState) -> bool {
    host.capacity != Capacity::Released
        && !(host.retired && host.capacity < Capacity::Releasing && players.contains(id))
}

/// How many processes release `name`'s hosts hold or will hold once admitted.
pub(crate) fn held(state: &State, name: &str) -> usize {
    let players = claimed(state, |_| true);
    state.hosts.iter().filter(|(id, host)| host.release == name && holds_process(&players, id, host)).count()
}

/// Releases the hosts never admitted that nothing needs, when `recovered`: retired ones, and cold ones with no claim that
/// may still admit its player. Before recovery finishes, a restore may have lost the admission of a host whose JVM
/// survived. Then admits requested hosts within each release's free processes, those players wait on first.
pub(crate) fn admit(state: &mut State, now: u64, recovered: bool) -> Result<()> {
    let players = claimed(state, |_| true);
    let waiting = claimed(state, |claim| claim.phase != Phase::Withdrawing && !claim.expired(now));
    let unneeded: Vec<_> = state
        .hosts
        .iter()
        .filter(|(id, host)| {
            recovered
                && !host.admitted
                && host.capacity != Capacity::Released
                && (host.retired || (host.warm.is_none() && !waiting.contains(*id)))
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in unneeded {
        release_unlaunched(state, &id)?;
    }
    let mut free: BTreeMap<_, _> =
        state.releases.iter().map(|(name, row)| (name.clone(), usize::from(row.release.max_processes))).collect();
    for (_, host) in state.hosts.iter().filter(|(id, host)| host.admitted && holds_process(&players, id, host)) {
        if let Some(free) = free.get_mut(&host.release) {
            *free = free.saturating_sub(1);
        }
    }
    let mut requested: Vec<_> = state
        .hosts
        .iter()
        .filter(|(_, host)| !host.admitted && !host.retired && host.capacity == Capacity::Requested)
        .map(|(id, host)| (host.warm.is_some(), id.clone(), host.release.clone()))
        .collect();
    requested.sort();
    for (_, id, release) in requested {
        if let Some(free) = free.get_mut(&release).filter(|free| **free > 0)
            && let Some(host) = state.hosts.get_mut(&id)
        {
            *free -= 1;
            host.admitted = true;
        }
    }
    Ok(())
}

/// Releases never admitted host `id` with its sessions and the claims on them, which no runtime holds.
fn release_unlaunched(state: &mut State, id: &str) -> Result<()> {
    let from = state.hosts.get(id).map_or(Capacity::Released, |host| host.capacity);
    released(state, id, from)?;
    let open: Vec<_> = state
        .claims
        .iter()
        .filter(|(_, claim)| claim.phase != Phase::Released)
        .filter(|(_, claim)| state.sessions.get(&claim.session).is_some_and(|session| session.host == id))
        .map(|(operation, _)| operation.clone())
        .collect();
    for operation in open {
        crate::delivery::release(state, &operation)?;
    }
    Ok(())
}

impl Control {
    /// The commit before each capacity pass: a pool pass, once recovery has fenced surviving JVMs, then admission. The
    /// pools launch nothing while control drains.
    pub(crate) fn plan_capacity(&self) -> Result<()> {
        let recovered = self.recovery.open()?;
        let now = crate::now_ms();
        self.update(|state| {
            if recovered {
                let launch = !self.draining.load(std::sync::atomic::Ordering::Acquire);
                let waiting =
                    |deployment: &str, session_type: &str| self.backoff.waiting(deployment, session_type, now);
                crate::pools::tend(state, now, launch, waiting);
            }
            admit(state, now, recovered)
        })
    }
}
