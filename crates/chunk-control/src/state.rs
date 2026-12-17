mod entities;
pub(crate) mod feed;
mod store;

use std::{
    collections::BTreeSet,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
};

use chunk_proto::control::v1::{ClaimIdentity, ClaimRequest};
use chunk_store::DocumentKey;
use imbl::OrdMap;
use prost::Message;
use sha2::{Digest, Sha256};

use crate::{Config, Error, Release, Result};
use entities::Stamp;
pub(crate) use entities::{
    Capacity, Claim, Drain, Holder, HostState, Machine, Meta, MoveFailure, MoveIntent, OperatorCall, OperatorMethod,
    Phase, PlayerState, ReleaseDrain, ReleaseState, Roster, SessionState, UNADMITTED_MS, Withdrawal,
};
pub use entities::{Generation, Launch, MachineKind};

/// Its maps share structure with the states they were cloned from, so a clone is cheap and diffing it against its
/// origin visits only the rows that changed.
#[derive(Clone, Default)]
pub(crate) struct State {
    pub config: Vec<u8>,
    /// The release new placements use.
    pub current: Option<String>,
    /// The deployments asked to stop at once, rather than drain, until their backend versions are released.
    pub stopping: BTreeSet<String>,
    pub releases: OrdMap<String, ReleaseState>,
    pub hosts: OrdMap<String, HostState>,
    pub sessions: OrdMap<String, SessionState>,
    pub players: OrdMap<String, PlayerState>,
    pub claims: OrdMap<String, Claim>,
    pub method_sequence: u64,
    pub moves: OrdMap<String, MoveIntent>,
    /// The operation IDs of the moves out of each claim, by the claim's operation ID. Derived from `moves`, not stored.
    pub move_sources: OrdMap<String, BTreeSet<String>>,
    pub drains: OrdMap<String, Drain>,
    /// What each of the operator's operation IDs is bound to.
    pub operator_calls: OrdMap<String, OperatorCall>,
    pub rosters: OrdMap<String, Roster>,
    /// Machines core minted credentials for, by ID.
    pub machines: OrdMap<String, Machine>,
    /// What remote runners start on each host, by host ID.
    pub launches: OrdMap<String, Launch>,
    /// The store epoch, fixed while control runs.
    pub epoch: u64,
    /// The revision of the last commit this state includes. App commits share the log, so later revisions may
    /// belong to them.
    pub revision: u64,
}

impl State {
    pub fn position(&self) -> Generation {
        Generation { epoch: self.epoch, revision: self.revision }
    }

    /// Whether `host`'s runtime is confirmed to have exited.
    pub fn released(&self, host: &str) -> bool {
        self.hosts.get(host).is_some_and(|host| host.capacity == Capacity::Released)
    }

    /// The arrived claim `identity` names, if it is still current and owns its player.
    pub fn arrived_claim(&self, identity: &ClaimIdentity) -> Option<&Claim> {
        let operation = &identity.operation_id;
        self.claims.get(operation).filter(|claim| {
            claim.identity(operation) == *identity
                && claim.phase == Phase::Arrived
                && self.players.get(&claim.player).and_then(|owner| owner.current.as_ref()) == Some(operation)
        })
    }

    /// The release `host` runs.
    pub fn host_release(&self, host: &str) -> Result<&Arc<Release>> {
        let name = &self.hosts.get(host).ok_or(Error::Invalid("unknown host"))?.release;
        Ok(&self.releases.get(name).ok_or(Error::Invalid("unknown release"))?.release)
    }

    /// The release that places `request`, which is always the current one. A claim admitted in another release, as a
    /// login names in its request and a move in `approved`, is rejected as unavailable so its proxy admits it again.
    pub fn placing(&self, request: &ClaimRequest, approved: &str) -> Result<(String, Arc<Release>)> {
        let name = self.current.clone().ok_or(Error::Invalid("no current release"))?;
        let admitted = if request.source.is_none() { request.deployment.as_str() } else { approved };
        if !admitted.is_empty() && admitted != name {
            return Err(Error::Unresolved(crate::ROUTE_AGAIN));
        }
        let release = self.releases.get(&name).ok_or(Error::Invalid("unknown release"))?;
        Ok((name, release.release.clone()))
    }

    /// Re-indexes [`State::move_sources`] for the `written` moves, as they were in `previous` and are now.
    fn index_moves<'a>(&mut self, previous: &State, written: impl IntoIterator<Item = &'a str>) {
        let source = |intent: &MoveIntent| {
            ClaimRequest::decode(intent.request.as_slice()).ok()?.source.map(|source| source.operation_id)
        };
        for id in written {
            if let Some(from) = previous.moves.get(id).and_then(source)
                && let Some(ids) = self.move_sources.get_mut(&from)
            {
                ids.remove(id);
                if ids.is_empty() {
                    self.move_sources.remove(&from);
                }
            }
            if let Some(from) = self.moves.get(id).and_then(source) {
                self.move_sources.entry(from).or_default().insert(id.to_owned());
            }
        }
    }

    /// Replaces the generation `from` with `to` in the `stamped` rows: those a commit wrote naming
    /// [`Generation::PENDING`], the only ones that can name `from`, since committed state never does.
    fn restamp(&mut self, from: Generation, to: Generation, stamped: &[DocumentKey]) {
        for key in stamped {
            if key.table == store::CLAIMS
                && let Some(claim) = self.claims.get_mut(&key.id)
            {
                claim.restamp(from, to);
            } else if key.table == store::MOVES
                && let Some(intent) = self.moves.get_mut(&key.id)
            {
                intent.restamp(from, to);
            }
        }
        entities::restamp_wire(&mut self.method_sequence, from, to);
    }

    /// Clears `operation` from its player's ownership, forgetting players that no longer own a claim.
    pub fn disown(&mut self, player: &str, operation: &str) {
        if let Some(owner) = self.players.get_mut(player) {
            if owner.current.as_deref() == Some(operation) {
                owner.current = None;
            }
            if owner.pending.as_deref() == Some(operation) {
                owner.pending = None;
            }
            if owner.current.is_none() && owner.pending.is_none() {
                self.players.remove(player);
            }
        }
    }
}

/// Applies `change` to the rows `select` accepts, copying only the nodes that hold them.
pub(crate) fn modify<T: Clone>(
    rows: &mut OrdMap<String, T>,
    mut select: impl FnMut(&str, &T) -> bool,
    mut change: impl FnMut(&str, &mut T),
) {
    let ids: Vec<_> = rows.iter().filter(|(id, row)| select(id, row)).map(|(id, _)| id.clone()).collect();
    for id in ids {
        if let Some(row) = rows.get_mut(&id) {
            change(&id, row);
        }
    }
}

/// The control state `system` stores, read without serving it. Blocks on the store.
pub(crate) fn load(system: chunk_backend::System) -> Result<State> {
    store::Store::new(system)?.load()
}

/// The durable control state. Reads share the last published state. Updates apply in turn to the tip, the state every
/// accepted update leads to, and wait until a group commit makes them durable and publishes them: while one group of
/// updates commits through the environment's system lane, the next collects, so a slow sync delays updates without
/// limiting how many commit. Waits block their thread, never an async worker's other tasks.
pub(crate) struct Authority {
    system: chunk_backend::System,
    store: Mutex<Writable>,
    groups: Mutex<Groups>,
    /// Signalled when a group commit ends.
    committed: Condvar,
    /// The last committed state, with the claim changes that led to it.
    feed: feed::Feed,
    /// Runs once inside the next group commit, before it is written, while no other group commits.
    #[cfg(test)]
    pub committing: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Runs once in the next cut, after it recovered and before it selects its group.
    #[cfg(test)]
    cutting: Mutex<Option<CuttingHook>>,
}

struct Writable {
    store: store::Store,
    /// The published state with every accepted update since. Rows of the committing group name its
    /// [`Generation::committing`] generation; the open group's name [`Generation::PENDING`].
    tip: Arc<State>,
}

#[cfg(test)]
type CuttingHook = Box<dyn FnOnce(&Authority) + Send>;

/// Whether a group of updates committed, once known.
type Outcome = Arc<OnceLock<bool>>;

#[derive(Default)]
struct Groups {
    /// The open group's outcome, once an update joined it.
    open: Option<Outcome>,
    /// The outcome of the group being committed, if one is.
    committing: Option<Outcome>,
    /// Groups committed so far.
    count: u64,
    /// The last group's placeholder generation, its commit's generation, and the rows that named it, until the tip
    /// names the commit's generation.
    resolve: Option<(Generation, Generation, Vec<DocumentKey>)>,
    /// Set after a failed commit, whose outcome is unknown, until state is reloaded from storage.
    stale: bool,
}

/// A group of updates cut from the tip for one commit.
struct Cut {
    base: Arc<State>,
    next: Arc<State>,
    writes: store::Writes,
    stamped: Vec<DocumentKey>,
    placeholder: Generation,
    outcome: Outcome,
}

impl Authority {
    /// Opens the environment's control state, first dropping every row when `fresh`.
    pub fn open(system: chunk_backend::System, config: &Config, fresh: bool) -> Result<Self> {
        let store = store::Store::new(system.clone())?;
        if fresh {
            store.drop_all()?;
        }
        let state = Arc::new(store.load()?);
        let authority = Self {
            system,
            store: Mutex::new(Writable { store, tip: state.clone() }),
            groups: Mutex::default(),
            committed: Condvar::new(),
            feed: feed::Feed::new(State::clone(&state)),
            #[cfg(test)]
            committing: Mutex::default(),
            #[cfg(test)]
            cutting: Mutex::default(),
        };
        let fingerprint = Sha256::digest(serde_json::to_vec(config)?).to_vec();
        authority.update(|state| {
            if state.config.is_empty() {
                state.config.clone_from(&fingerprint);
            }
            if state.config != fingerprint {
                return Err(Error::Invalid("control configuration changed"));
            }
            Ok(())
        })?;
        Ok(authority)
    }

    pub fn read(&self) -> Result<Arc<State>> {
        self.feed.state()
    }

    /// Applies `change` to the tip and returns once it is published, along with every update it may have read.
    pub fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        crate::blocking(|| {
            let (result, outcome) = self.apply(&mut *self.lock()?, change)?;
            if let Some(outcome) = outcome {
                self.settle(&outcome)?;
            }
            Ok(result)
        })
    }

    /// Excludes other writers until the returned guard drops, once every update accepted before is published.
    pub fn writer(&self) -> Result<Writer<'_>> {
        crate::blocking(|| {
            let mut writer = Writer { authority: self, store: self.lock()? };
            writer.flush()?;
            Ok(writer)
        })
    }

    /// Stops committing and releases the environment, so another authority can open it.
    pub fn close(&self) -> Result<()> {
        crate::blocking(|| {
            self.lock()?.store.close();
            // A group cut before the store closed may still be committing.
            let mut groups = self.groups()?;
            while groups.committing.is_some() {
                groups = self.committed.wait(groups).map_err(|_| poisoned())?;
            }
            Ok(())
        })
    }

    pub fn feed(&self) -> &feed::Feed {
        &self.feed
    }

    /// Whether the environment store can no longer commit.
    pub fn stopped(&self) -> bool {
        self.system.stopped()
    }

    /// The state every accepted update leads to.
    #[cfg(test)]
    pub fn tip(&self) -> Arc<State> {
        self.store.lock().unwrap().tip.clone()
    }

    fn lock(&self) -> Result<MutexGuard<'_, Writable>> {
        self.store.lock().map_err(|_| poisoned())
    }

    fn groups(&self) -> Result<MutexGuard<'_, Groups>> {
        self.groups.lock().map_err(|_| poisoned())
    }

    /// Applies `change` to the tip, returning the outcome of the group whose commit publishes what it read and wrote.
    fn apply<T>(
        &self,
        store: &mut Writable,
        change: impl FnOnce(&mut State) -> Result<T>,
    ) -> Result<(T, Option<Outcome>)> {
        self.recover(store)?;
        let previous = store.tip.clone();
        // The commit `previous` rests on, which an update that writes nothing must wait for.
        let dependency = {
            let groups = self.groups()?;
            if groups.stale {
                return Err(Error::Unresolved(COMMIT_FAILED));
            }
            groups.open.clone().or_else(|| groups.committing.clone())
        };
        let mut next = State::clone(&previous);
        let result = change(&mut next)?;
        let writes = store::Store::writes(&previous, &next)?;
        if writes.is_empty() {
            return Ok((result, dependency));
        }
        let mut groups = self.groups()?;
        // A commit failed since `recover`, so the tip may hold its updates.
        if groups.stale {
            return Err(Error::Unresolved(COMMIT_FAILED));
        }
        let moves = writes.keys().filter(|(key, _)| key.table == store::MOVES).map(|(key, _)| key.id.as_str());
        next.index_moves(&previous, moves);
        store.tip = Arc::new(next);
        Ok((result, Some(groups.open.get_or_insert_default().clone())))
    }

    /// Names the last committed group's generation in the tip, and reloads state from storage after a failed commit.
    fn recover(&self, store: &mut Writable) -> Result<()> {
        let stale = {
            let mut groups = self.groups()?;
            if let Some((from, to, stamped)) = groups.resolve.take() {
                Arc::make_mut(&mut store.tip).restamp(from, to, &stamped);
            }
            groups.stale
        };
        if stale {
            // No group commits while state is stale: a cut recovers first.
            let loaded = store.store.load()?;
            self.feed.reset(loaded.clone())?;
            store.tip = Arc::new(loaded);
            self.groups()?.stale = false;
        }
        Ok(())
    }

    /// Returns once `outcome`'s group has committed, leading its commit unless another group is committing.
    fn settle(&self, outcome: &Outcome) -> Result<()> {
        loop {
            {
                let mut groups = self.groups()?;
                loop {
                    if let Some(&committed) = outcome.get() {
                        return if committed { Ok(()) } else { Err(Error::Unresolved(COMMIT_FAILED)) };
                    }
                    if groups.committing.is_none() {
                        break;
                    }
                    groups = self.committed.wait(groups).map_err(|_| poisoned())?;
                }
            }
            let cut = self.cut(&mut *self.lock()?)?;
            if let Some(cut) = cut {
                // Another leader may have committed this group meanwhile; a later group's failure is its own.
                let ours = Arc::ptr_eq(&cut.outcome, outcome);
                let committed = self.commit(cut);
                if ours {
                    return committed;
                }
            }
        }
    }

    /// Cuts the open group's updates from the tip for a commit, unless a group is committing or none is open.
    fn cut(&self, store: &mut Writable) -> Result<Option<Cut>> {
        store.store.check_open()?;
        self.recover(store)?;
        #[cfg(test)]
        if let Some(cutting) = self.cutting.lock().ok().and_then(|mut hook| hook.take()) {
            cutting(self);
        }
        let mut groups = self.groups()?;
        if groups.committing.is_some() {
            return Ok(None);
        }
        // Another leader may have committed since `recover`, so the tip is resolved under the guard that selects the
        // group, and no later commit can finish before the cut.
        if let Some((from, to, stamped)) = groups.resolve.take() {
            Arc::make_mut(&mut store.tip).restamp(from, to, &stamped);
        }
        let Some(outcome) = groups.open.take() else { return Ok(None) };
        let base = self.feed.state()?;
        let next = store.tip.clone();
        let writes = store::Store::writes(&base, &next)?;
        if writes.is_empty() {
            let _ = outcome.set(true);
            self.committed.notify_all();
            return Ok(None);
        }
        let stamped: Vec<_> = writes.pending_keys().cloned().collect();
        groups.count += 1;
        let placeholder = Generation::committing(groups.count);
        Arc::make_mut(&mut store.tip).restamp(Generation::PENDING, placeholder, &stamped);
        groups.committing = Some(outcome.clone());
        Ok(Some(Cut { base, next, writes, stamped, placeholder, outcome }))
    }

    /// Commits a cut group of updates as one transaction and publishes it. Rows that the updates gave
    /// [`Generation::PENDING`] get the `(epoch, revision)` of that commit.
    fn commit(&self, cut: Cut) -> Result<()> {
        let Cut { base, next, writes, stamped, placeholder, outcome } = cut;
        let touched = feed::touched(&base, &next, writes.keys().map(|(key, _)| key));
        #[cfg(test)]
        if let Some(committing) = self.committing.lock().ok().and_then(|mut hook| hook.take()) {
            committing();
        }
        let committed = store::commit(&self.system, next.epoch, writes);
        let mut groups = self.groups()?;
        groups.committing = None;
        let published = match committed {
            Ok(revision) if revision > base.revision => {
                let mut next = State::clone(&next);
                next.revision = revision;
                let position = next.position();
                next.restamp(Generation::PENDING, position, &stamped);
                groups.resolve = Some((placeholder, position, stamped));
                self.feed.record(next, touched)
            }
            outcome => Err(outcome.err().unwrap_or(Error::Unresolved("control commit revision went back"))),
        };
        if published.is_err() {
            // The open group's updates rest on this one's.
            groups.stale = true;
            if let Some(open) = groups.open.take() {
                let _ = open.set(false);
            }
        }
        let _ = outcome.set(published.is_ok());
        self.committed.notify_all();
        published
    }
}

const COMMIT_FAILED: &str = "a control commit failed";

fn poisoned() -> Error {
    Error::Unresolved("control authority poisoned")
}

pub(crate) struct Writer<'a> {
    authority: &'a Authority,
    store: MutexGuard<'a, Writable>,
}

impl Writer<'_> {
    /// Applies `change` to the current state and commits and publishes it, with any update accepted before it.
    pub fn update<T>(&mut self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        crate::blocking(|| {
            let (result, _) = self.authority.apply(&mut self.store, change)?;
            self.flush()?;
            Ok(result)
        })
    }

    /// Commits and publishes every accepted update, which other writers cannot add to meanwhile.
    fn flush(&mut self) -> Result<()> {
        let authority = self.authority;
        let mut groups = authority.groups()?;
        while groups.committing.is_some() {
            groups = authority.committed.wait(groups).map_err(|_| poisoned())?;
        }
        drop(groups);
        match authority.cut(&mut self.store)? {
            Some(cut) => authority.commit(cut),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
