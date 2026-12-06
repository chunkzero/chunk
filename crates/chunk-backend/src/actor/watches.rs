use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use crate::engine::DeploymentId;
use bytes::Bytes;
use chunk_store::Revision;
use tokio::sync::watch;

use super::index::{QueryId, ReadIndex};
use crate::{
    Error, Result,
    limits::{Limit, SUBSCRIPTION_BYTES},
    reads::{Change, Dependencies, View},
    service::{Call, GroupSubscription, GroupUpdate, Hold, Request},
    timing::{Phase, Timer},
};

type GroupId = u64;

const GROUP_RESULT_BYTES: usize = 1024 * 1024;
/// Bookkeeping charged per subscribed call, per query and per logged commit, beyond their payloads.
const ENTRY_BYTES: usize = 256;
/// Bookkeeping charged per read key, in the query and in the index.
const KEY_BYTES: usize = 64;
/// Commits logged in full during a batch; beyond this they are kept only by table.
const RECENT_BYTES: usize = 16 * 1024 * 1024;

/// Memory a group of `calls` holds while subscribed, not counting shared query results.
fn cost(calls: &[Call]) -> usize {
    calls.iter().map(|call| call.bytes() + ENTRY_BYTES).sum()
}

/// Subscriptions with the same identity share one evaluation. The caller is part of
/// the identity only after an evaluation read it.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    deployment: DeploymentId,
    function: String,
    arguments: String,
    caller: Option<String>,
}

impl Identity {
    fn new(call: &Call, caller: bool) -> Self {
        Self {
            deployment: call.deployment.clone(),
            function: call.function.clone(),
            arguments: call.arguments.as_str().to_owned(),
            caller: caller.then(|| call.caller.as_str().to_owned()),
        }
    }
}

struct Query {
    identity: Identity,
    /// Evaluation input; its caller belongs to one of the subscribers.
    call: Call,
    reads: Dependencies,
    result: Option<Result<Bytes>>,
    /// Unique per stored result, so groups can tell what changed.
    version: u64,
    /// Snapshot revision the stored result ran against.
    evaluated: Revision,
    /// The stored result is valid from its evaluation until this commit.
    stale: Option<Revision>,
    /// First commit since the current batch started that affected this query; it runs in the next batch.
    dirty: Option<Revision>,
    /// Queued or running in the current batch.
    scheduled: bool,
    /// Positions per group that subscribe to this query.
    groups: BTreeMap<GroupId, usize>,
}

struct Group {
    calls: Vec<Call>,
    queries: Vec<QueryId>,
    versions: Vec<u64>,
    revision: Revision,
    /// The version of the last published update.
    published: u64,
    sender: Option<watch::Sender<Result<GroupUpdate>>>,
    /// How far the published results hold, which subscribers read without being woken for each commit.
    hold: watch::Sender<Option<Hold>>,
    /// Held until every query has a result for the initial update.
    reply: Option<Request<GroupSubscription>>,
}

impl Group {
    fn closed(&self) -> bool {
        match &self.sender {
            Some(sender) => sender.is_closed(),
            None => self.reply.as_ref().is_none_or(|reply| reply.cancellation.is_cancelled()),
        }
    }
}

/// Every query in a batch runs against the same durable snapshot, so each group
/// can publish a consistent update when the batch completes, however commits interleave.
struct Batch {
    generation: u64,
    view: Arc<View>,
    queue: VecDeque<QueryId>,
    running: usize,
    /// Commit acknowledgments this batch covers.
    commits: Vec<Timer>,
}

/// A commit after the current batch's snapshot.
enum Commit {
    Changes(Arc<[Change]>),
    /// Collapsed history: any read of these tables may have missed a change.
    Tables(BTreeSet<String>),
}

pub(crate) struct Job {
    pub id: QueryId,
    pub call: Call,
    pub view: Arc<View>,
    generation: u64,
}

pub(super) struct Watches {
    queries: BTreeMap<QueryId, Query>,
    identities: BTreeMap<Identity, QueryId>,
    groups: BTreeMap<GroupId, Group>,
    index: ReadIndex,
    batch: Option<Batch>,
    /// Queries marked dirty for the next batch; entries may have been removed since.
    next: Vec<QueryId>,
    next_commits: Vec<Timer>,
    /// Commits after the current batch's snapshot. A completed evaluation checks its
    /// new reads against them, since the index only knew its previous reads.
    recent: Vec<(Revision, Commit)>,
    recent_bytes: usize,
    durable: Revision,
    /// Groups holding results evaluated past the durable revision, published once it catches up.
    withheld: BTreeSet<GroupId>,
    /// Announces `durable` once the holds it affects are recorded.
    announced: watch::Sender<Revision>,
    ids: u64,
    /// Estimated memory held by groups and queries, limited to `budget`.
    bytes: usize,
    budget: usize,
}

impl Watches {
    pub fn new(durable: Revision) -> Self {
        Self {
            queries: BTreeMap::new(),
            identities: BTreeMap::new(),
            groups: BTreeMap::new(),
            index: ReadIndex::default(),
            batch: None,
            next: Vec::new(),
            next_commits: Vec::new(),
            recent: Vec::new(),
            recent_bytes: 0,
            durable,
            withheld: BTreeSet::new(),
            announced: watch::Sender::new(durable),
            ids: 0,
            bytes: 0,
            budget: SUBSCRIPTION_BYTES,
        }
    }

    #[cfg(test)]
    fn with_budget(durable: Revision, budget: usize) -> Self {
        Self { budget, ..Self::new(durable) }
    }

    fn id(&mut self) -> u64 {
        self.ids += 1;
        self.ids
    }

    pub fn admits(&self, calls: &[Call]) -> bool {
        self.bytes + cost(calls) <= self.budget
    }

    pub fn references(&self, deployment: &DeploymentId) -> bool {
        self.groups.values().any(|group| group.calls.iter().any(|call| &call.deployment == deployment))
    }

    /// Closes the groups that subscribe to `deployment`, sending `error` to their subscribers.
    pub fn retire(&mut self, deployment: &DeploymentId, error: &Error) {
        let ids: Vec<_> = self
            .groups
            .iter()
            .filter(|(_, group)| group.calls.iter().any(|call| &call.deployment == deployment))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.close(id, Some(error));
        }
    }

    /// Registers a group. The reply completes once every query has a result.
    pub fn subscribe(&mut self, calls: Vec<Call>, reply: Request<GroupSubscription>) {
        let group = self.id();
        self.bytes += cost(&calls);
        let queries = calls.iter().map(|call| self.attach(call, group)).collect();
        self.groups.insert(
            group,
            Group {
                calls,
                queries,
                versions: Vec::new(),
                revision: Revision(0),
                published: 0,
                sender: None,
                hold: watch::Sender::new(None),
                reply: Some(reply),
            },
        );
        self.publish(group);
    }

    fn attach(&mut self, call: &Call, group: GroupId) -> QueryId {
        let id = [Identity::new(call, true), Identity::new(call, false)]
            .iter()
            .find_map(|identity| self.identities.get(identity).copied())
            .unwrap_or_else(|| self.create(call, false));
        *self.queries.get_mut(&id).expect("attached query").groups.entry(group).or_default() += 1;
        id
    }

    fn create(&mut self, call: &Call, caller: bool) -> QueryId {
        let id = self.id();
        self.bytes += call.bytes() + ENTRY_BYTES;
        let identity = Identity::new(call, caller);
        self.identities.insert(identity.clone(), id);
        self.queries.insert(
            id,
            Query {
                identity,
                call: call.clone(),
                reads: Dependencies::default(),
                result: None,
                version: 0,
                evaluated: Revision(0),
                stale: None,
                dirty: None,
                scheduled: false,
                groups: BTreeMap::new(),
            },
        );
        self.schedule(id);
        id
    }

    /// Runs a new query in the current batch while no invalidated query waits for the next
    /// one; otherwise it waits too, so newcomers cannot keep the current batch from finishing.
    fn schedule(&mut self, id: QueryId) {
        let query = self.queries.get_mut(&id).expect("scheduled query");
        if let Some(batch) = self.batch.as_mut().filter(|_| self.next.is_empty()) {
            query.scheduled = true;
            batch.queue.push_back(id);
        } else if query.dirty.is_none() {
            query.dirty = Some(self.durable);
            self.next.push(id);
        }
    }

    /// Marks the queries a durable commit affected for the next batch. `bytes` estimates its changes.
    pub fn changed(&mut self, revision: Revision, changes: Arc<[Change]>, bytes: usize) {
        self.durable = revision;
        let mut affected = BTreeSet::new();
        self.index.affected(&changes, &mut affected);
        for id in &affected {
            self.invalidate(*id, revision);
        }
        if self.batch.is_some() {
            self.log(revision, changes, bytes);
        }
        if !affected.is_empty() {
            self.next_commits.push(Timer::start());
        }
        for group in std::mem::take(&mut self.withheld) {
            if self.groups.contains_key(&group) {
                self.publish(group);
            }
        }
        self.announced.send_replace(revision);
    }

    /// A schema activation invalidates every query and restarts at the new snapshot.
    pub fn barrier(&mut self, revision: Revision) {
        self.durable = revision;
        if let Some(batch) = self.batch.take() {
            self.next_commits.extend(batch.commits);
        }
        self.clear_log();
        let ids: Vec<_> = self.queries.keys().copied().collect();
        for id in ids {
            let query = self.queries.get_mut(&id).expect("query");
            query.scheduled = false;
            self.invalidate(id, revision);
        }
        self.announced.send_replace(revision);
    }

    /// Logs a commit for the running batch. Past `RECENT_BYTES`, the log collapses to the
    /// tables changed since its first commit, which conservatively covers every change.
    fn log(&mut self, revision: Revision, changes: Arc<[Change]>, bytes: usize) {
        self.recent_bytes += bytes + ENTRY_BYTES;
        self.recent.push((revision, Commit::Changes(changes)));
        if self.recent_bytes <= RECENT_BYTES {
            return;
        }
        let first = self.recent[0].0;
        let mut tables = BTreeSet::new();
        for (_, commit) in self.recent.drain(..) {
            match commit {
                Commit::Changes(changes) => tables.extend(changes.iter().map(|change| change.key.table.clone())),
                Commit::Tables(names) => tables.extend(names),
            }
        }
        self.recent_bytes = tables.iter().map(|table| table.len() + ENTRY_BYTES).sum();
        self.recent.push((first, Commit::Tables(tables)));
    }

    fn clear_log(&mut self) {
        self.recent.clear();
        self.recent_bytes = 0;
    }

    fn invalidate(&mut self, id: QueryId, revision: Revision) {
        let Some(query) = self.queries.get_mut(&id) else {
            return;
        };
        if query.dirty.is_none() {
            query.dirty = Some(revision);
            self.next.push(id);
        }
        if query.stale.is_none() {
            query.stale = Some(revision);
            let groups: Vec<_> = query.groups.keys().copied().collect();
            for group in groups {
                self.hold(group);
            }
        }
    }

    /// Takes the next evaluation, starting a batch against `latest` when none is running,
    /// including when the running batch finishes because its queued queries were removed.
    pub fn next_job(&mut self, latest: impl FnOnce() -> Arc<View>) -> Option<Job> {
        let mut latest = Some(latest);
        loop {
            if self.batch.is_none() && !self.next.is_empty() {
                // A started batch always yields a job, so `latest` is needed at most once.
                let latest = latest.take()?;
                self.sweep();
                self.start(latest());
            }
            let batch = self.batch.as_mut()?;
            while let Some(id) = batch.queue.pop_front() {
                if let Some(query) = self.queries.get(&id) {
                    batch.running += 1;
                    return Some(Job {
                        id,
                        call: query.call.clone(),
                        view: batch.view.clone(),
                        generation: batch.generation,
                    });
                }
            }
            self.finish();
            if self.batch.is_some() {
                return None;
            }
        }
    }

    fn start(&mut self, view: Arc<View>) {
        let mut queue = VecDeque::new();
        for id in std::mem::take(&mut self.next) {
            if let Some(query) = self.queries.get_mut(&id)
                && query.dirty.take().is_some()
            {
                query.scheduled = true;
                queue.push_back(id);
            }
        }
        if queue.is_empty() {
            for commit in std::mem::take(&mut self.next_commits) {
                commit.stop(Phase::FanOut);
            }
            return;
        }
        self.clear_log();
        self.batch = Some(Batch {
            generation: self.id(),
            view,
            queue,
            running: 0,
            commits: std::mem::take(&mut self.next_commits),
        });
    }

    fn finish(&mut self) {
        if self.batch.as_ref().is_some_and(|batch| batch.queue.is_empty() && batch.running == 0) {
            let batch = self.batch.take().expect("finished batch");
            for commit in batch.commits {
                commit.stop(Phase::FanOut);
            }
            self.clear_log();
        }
    }

    pub fn complete(&mut self, job: &Job, result: Result<Bytes>, reads: Dependencies) {
        let (id, generation) = (job.id, job.generation);
        let Some(batch) = self.batch.as_mut().filter(|batch| batch.generation == generation) else {
            return;
        };
        batch.running -= 1;
        let evaluated = batch.view.revision;
        if self.queries.contains_key(&id) {
            self.store(id, evaluated, result, reads);
        }
        self.finish();
    }

    fn store(&mut self, id: QueryId, evaluated: Revision, result: Result<Bytes>, reads: Dependencies) {
        let missed = self
            .recent
            .iter()
            .find(|(_, commit)| {
                reads.time
                    || match commit {
                        Commit::Changes(changes) => reads.affected(changes),
                        Commit::Tables(tables) => reads.touches(tables),
                    }
            })
            .map(|(revision, _)| *revision);
        let version = self.id();
        let query = self.queries.get_mut(&id).expect("stored query");
        query.scheduled = false;
        // Commits that marked this query dirty during the batch all follow its snapshot.
        query.stale = query.dirty.into_iter().chain(missed).min();
        if query.dirty.is_none() && missed.is_some() {
            query.dirty = missed;
            self.next.push(id);
        }
        self.index.remove(id, &query.reads);
        self.index.insert(id, &reads);
        let split = reads.caller && query.identity.caller.is_none();
        let (before, after) = (reads_bytes(&query.reads), reads_bytes(&reads));
        let mut grew = after > before;
        self.bytes = self.bytes + after - before;
        query.reads = reads;
        query.evaluated = evaluated;
        if query.result.as_ref().is_none_or(|previous| !same(previous, &result)) {
            let (before, after) = (result_bytes(query.result.as_ref()), result_bytes(Some(&result)));
            grew |= after > before;
            self.bytes = self.bytes + after - before;
            query.result = Some(result);
            query.version = version;
        }
        let groups: Vec<_> = query.groups.keys().copied().collect();
        if grew && self.bytes > self.budget {
            let error = Limit::SubscriptionMemory.exceeded();
            for group in groups {
                self.close(group, Some(&error));
            }
            return;
        }
        if split {
            self.split(id);
        }
        for group in groups {
            self.publish(group);
        }
    }

    /// The query read its caller, so its result only holds for subscribers with that caller.
    /// The others move to queries keyed by their own caller and run in this batch.
    fn split(&mut self, id: QueryId) {
        let query = self.queries.get_mut(&id).expect("split query");
        // Detaching may remove this query when its own caller already unsubscribed.
        let caller = query.call.caller.as_str().to_owned();
        let identity = Identity::new(&query.call, true);
        let groups: Vec<_> = query.groups.keys().copied().collect();
        self.identities.remove(&query.identity);
        query.identity = identity.clone();
        self.identities.insert(identity, id);
        for group in groups {
            for position in 0..self.groups[&group].queries.len() {
                let entry = &self.groups[&group];
                if !self.queries.contains_key(&id) {
                    return;
                }
                if entry.queries[position] != id || entry.calls[position].caller.as_str() == caller {
                    continue;
                }
                let call = entry.calls[position].clone();
                let target = match self.identities.get(&Identity::new(&call, true)) {
                    Some(target) => *target,
                    None => self.create(&call, true),
                };
                *self.queries.get_mut(&target).expect("split target").groups.entry(group).or_default() += 1;
                self.groups.get_mut(&group).expect("split group").queries[position] = target;
                self.detach(id, group);
            }
        }
    }

    /// Publishes the group if its queries agree on a revision and any result changed, then records how far its
    /// published results hold.
    fn publish(&mut self, id: GroupId) {
        self.publish_changed(id);
        self.hold(id);
    }

    fn publish_changed(&mut self, id: GroupId) {
        let group = &self.groups[&id];
        let mut first = Revision(0);
        let mut last = self.durable;
        for query in &group.queries {
            let query = &self.queries[query];
            if query.result.is_none() {
                return;
            }
            first = first.max(query.evaluated);
            if let Some(stale) = query.stale {
                last = last.min(Revision(stale.0.saturating_sub(1)));
            }
        }
        if first > self.durable {
            self.withheld.insert(id);
        }
        if first > last || last < group.revision {
            return;
        }
        let versions: Vec<_> = group.queries.iter().map(|query| self.queries[query].version).collect();
        if group.sender.is_some() && versions == group.versions {
            return;
        }
        let mut bytes = 0;
        let results = group
            .queries
            .iter()
            .map(|query| {
                self.queries[query].result.clone().expect("published result").and_then(|json| {
                    bytes += json.len();
                    if bytes > GROUP_RESULT_BYTES {
                        return Err(Error::Invalid("query group result limit"));
                    }
                    Ok(json)
                })
            })
            .collect();
        let version = self.id();
        let update = GroupUpdate { revision: last, results, version };
        let group = self.groups.get_mut(&id).expect("published group");
        group.versions = versions;
        group.revision = last;
        group.published = version;
        if let Some(sender) = &group.sender {
            let _ = sender.send_replace(Ok(update));
        } else if let Some(reply) = group.reply.take() {
            let (sender, receiver) = watch::channel(Ok(update));
            group.sender = Some(sender);
            reply.finish(Ok(GroupSubscription::new(receiver, group.hold.subscribe(), self.announced.subscribe())));
        }
    }

    /// Records the revisions at which the group's published results hold: none once a result changed, otherwise from
    /// the latest evaluation of any of them until a commit invalidates one.
    fn hold(&self, id: GroupId) {
        let Some(group) = self.groups.get(&id).filter(|group| group.sender.is_some()) else {
            return;
        };
        let hold = self.holding(group);
        group.hold.send_if_modified(|current| {
            let changed = *current != hold;
            *current = hold;
            changed
        });
    }

    fn holding(&self, group: &Group) -> Option<Hold> {
        let mut hold = Hold { version: group.published, from: Revision(0), until: None };
        for (query, version) in group.queries.iter().zip(&group.versions) {
            let query = &self.queries[query];
            if query.version != *version {
                return None;
            }
            hold.from = hold.from.max(query.evaluated);
            if let Some(stale) = query.stale {
                let last = Revision(stale.0.saturating_sub(1));
                hold.until = Some(hold.until.map_or(last, |until| until.min(last)));
            }
        }
        Some(hold)
    }

    /// Drops groups whose subscribers went away, and queries nobody subscribes to.
    pub fn sweep(&mut self) {
        let closed: Vec<_> = self.groups.iter().filter(|(_, group)| group.closed()).map(|(id, _)| *id).collect();
        for id in closed {
            self.close(id, None);
        }
    }

    /// Removes a group, first sending `error` to its subscriber.
    fn close(&mut self, id: GroupId, error: Option<&Error>) {
        let Some(group) = self.groups.remove(&id) else {
            return;
        };
        self.bytes -= cost(&group.calls);
        for query in &group.queries {
            self.detach(*query, id);
        }
        if let Some(error) = error {
            reject(group, error);
        }
    }

    fn detach(&mut self, id: QueryId, group: GroupId) {
        let query = self.queries.get_mut(&id).expect("detached query");
        let positions = query.groups.get_mut(&group).expect("detached group");
        *positions -= 1;
        if *positions == 0 {
            query.groups.remove(&group);
        }
        if query.groups.is_empty() {
            let query = self.queries.remove(&id).expect("unsubscribed query");
            self.bytes -=
                query.call.bytes() + ENTRY_BYTES + result_bytes(query.result.as_ref()) + reads_bytes(&query.reads);
            if self.identities.get(&query.identity) == Some(&id) {
                self.identities.remove(&query.identity);
            }
            self.index.remove(id, &query.reads);
        }
    }

    pub fn fail(&mut self, error: &Error) {
        for (_, group) in std::mem::take(&mut self.groups) {
            reject(group, error);
        }
        *self = Self { budget: self.budget, ..Self::new(self.durable) };
    }
}

fn reject(group: Group, error: &Error) {
    if let Some(sender) = group.sender {
        let _ = sender.send_replace(Err(error.clone()));
    } else if let Some(reply) = group.reply {
        reply.finish(Err(error.clone()));
    }
}

fn result_bytes(result: Option<&Result<Bytes>>) -> usize {
    match result {
        Some(Ok(json)) => json.len(),
        Some(Err(error)) => error.to_string().len(),
        None => 0,
    }
}

/// Estimates what a query's reads hold, here and in the index: each key plus bookkeeping.
fn reads_bytes(reads: &Dependencies) -> usize {
    let points: usize = reads.points.iter().map(|key| key.table.len() + key.id.len() + KEY_BYTES).sum();
    let ranges: usize = reads
        .ranges
        .iter()
        .map(|range| {
            range.table.len()
                + range.start.as_ref().map_or(0, String::len)
                + range.end.as_ref().map_or(0, String::len)
                + KEY_BYTES
        })
        .sum();
    let indexes: usize = reads
        .indexes
        .iter()
        .map(|(query, fields)| {
            serde_json::to_vec(query).map_or(0, |key| key.len())
                + fields.iter().map(String::len).sum::<usize>()
                + KEY_BYTES
        })
        .sum();
    points + ranges + indexes
}

fn same(a: &Result<Bytes>, b: &Result<Bytes>) -> bool {
    match (a, b) {
        (Ok(a), Ok(b)) => a == b,
        (Err(a), Err(b)) => a.to_string() == b.to_string(),
        _ => false,
    }
}

#[cfg(test)]
mod tests;
