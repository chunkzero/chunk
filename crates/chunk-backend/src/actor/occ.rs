//! Optimistic concurrency for mutations. Workers execute them against snapshots of the view, and the engine thread,
//! the only committer, validates each result in arrival order: a result whose reads no app commit staged since its
//! snapshot changed is staged, and any other runs again against a newer snapshot.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

use super::{Actor, State, workers::Ticket};
use crate::{
    Error, Result,
    engine::{Execution, Mode, ScheduleIntent},
    limits::Limit,
    reads::{Change, Commit, Dependencies},
};

/// Executions a mutation may take before it fails as contended.
pub(super) const MAX_EXECUTIONS: u32 = 8;
/// Bookkeeping charged per logged commit beyond its changes.
const ENTRY_BYTES: usize = 256;

/// Bookkeeping charged per job intent or log beyond its text.
pub(super) const ITEM_BYTES: usize = 64;

/// What a worker returned for one execution of a mutation.
pub(super) struct Executed {
    pub operation: String,
    pub execution: u64,
    /// The app commits staged before the view it read.
    pub snapshot: u64,
    pub result: Result<Execution>,
    pub reads: Dependencies,
}

/// What an execution that conflicted keeps while its mutation waits to run again, with the bytes it charges to the
/// pending mutation budget.
pub(super) struct Retained {
    pub reads: Dependencies,
    bytes: usize,
}

impl Retained {
    pub fn new(reads: Dependencies) -> Self {
        let bytes = reads.bytes();
        Self { reads, bytes }
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Estimates what a finished execution holds: its writes, value, scheduled jobs and logs. Its reads are separate.
fn execution_bytes(execution: &Execution) -> usize {
    let writes: usize = execution
        .writes
        .iter()
        .map(|write| {
            write.key.table.len() + write.key.id.len() + write.value.as_ref().map_or(0, |v| v.to_string().len())
        })
        .sum();
    let jobs: usize = execution
        .jobs
        .iter()
        .map(|job| {
            ITEM_BYTES
                + match job {
                    ScheduleIntent::RunAt { id, function, arguments, .. } => {
                        id.as_ref().map_or(0, String::len) + function.len() + arguments.to_string().len()
                    }
                    ScheduleIntent::Cancel { id } | ScheduleIntent::Retry { id, .. } => id.len(),
                }
        })
        .sum();
    let logs: usize = execution.logs.iter().map(|log| ITEM_BYTES + log.level.len() + log.message.len()).sum();
    writes + execution.value.len() + jobs + logs
}

/// The app commits staged since the oldest snapshot an execution awaiting validation read.
#[derive(Default)]
struct History {
    /// App commits staged so far. The view holds the state after this many, and a snapshot is named by its count.
    staged: u64,
    /// Each logged commit by the count it brought `staged` to, with the bytes it charges.
    log: VecDeque<(u64, Commit, usize)>,
    bytes: usize,
    /// Changes the log keeps in full; beyond this it collapses to the tables they changed.
    limit: usize,
    /// Snapshots that executions awaiting validation read, with how many read each.
    pins: BTreeMap<u64, usize>,
}

impl History {
    fn pin(&mut self) -> u64 {
        *self.pins.entry(self.staged).or_default() += 1;
        self.staged
    }

    fn unpin(&mut self, snapshot: u64) {
        if let Some(count) = self.pins.get_mut(&snapshot) {
            *count -= 1;
            if *count == 0 {
                self.pins.remove(&snapshot);
            }
        }
        self.trim();
    }

    /// Logs the next staged commit. Past its limit the log collapses to the tables changed since its first
    /// commit, keyed by its last, which conservatively covers every change.
    fn record(&mut self, changes: Arc<[Change]>, bytes: usize) {
        self.staged += 1;
        self.log.push_back((self.staged, Commit::Changes(changes), bytes + ENTRY_BYTES));
        self.bytes += bytes + ENTRY_BYTES;
        self.trim();
        if self.bytes > self.limit {
            let tables: BTreeSet<_> = self.log.drain(..).flat_map(|(_, commit, _)| commit.tables()).collect();
            self.bytes = tables.iter().map(|table| table.len() + ENTRY_BYTES).sum();
            self.log.push_back((self.staged, Commit::Tables(tables), self.bytes));
        }
    }

    /// Whether an app commit staged after `snapshot` changed something `reads` read.
    fn conflicts(&self, snapshot: u64, reads: &Dependencies) -> bool {
        self.log.iter().rev().take_while(|(staged, ..)| *staged > snapshot).any(|(_, commit, _)| commit.affects(reads))
    }

    /// Forgets the commits every pinned snapshot includes, and all of them while none is pinned.
    fn trim(&mut self) {
        let oldest = self.pins.keys().next().copied().unwrap_or(self.staged);
        while self.log.front().is_some_and(|(staged, ..)| *staged <= oldest) {
            let (_, _, bytes) = self.log.pop_front().expect("logged commit");
            self.bytes -= bytes;
        }
    }
}

/// Mutations waiting for a worker, and executions the committer hasn't validated.
#[derive(Default)]
pub(super) struct Occ {
    history: History,
    /// Prepared mutations waiting for their first execution, oldest first.
    ready: VecDeque<String>,
    /// Mutations that conflicted, oldest first. They run one at a time, ahead of `ready`.
    contended: VecDeque<String>,
    /// The contended execution running, and what its mutation read in its previous execution.
    priority: Option<(u64, Retained)>,
    /// Results whose effective writes would change what the priority execution read, validated once it is, each with
    /// the bytes it retains until then.
    held: Vec<(Executed, usize)>,
    /// Executions issued so far.
    issued: u64,
}

impl Occ {
    /// Keeps up to `history` bytes of commits in full to validate executions against.
    pub fn new(history: usize) -> Self {
        Self { history: History { limit: history, ..History::default() }, ..Self::default() }
    }

    pub fn ready(&mut self, operation: String) {
        self.ready.push_back(operation);
    }

    /// Bytes the held results and the priority execution's reads retain, which count against the pending mutation
    /// budget until they are validated or cleared.
    pub fn retained(&self) -> usize {
        self.held.iter().map(|(_, bytes)| bytes).sum::<usize>()
            + self.priority.as_ref().map_or(0, |(_, retained)| retained.bytes())
    }

    /// Forgets queued mutations and held results, whose mutations were failed.
    pub fn clear(&mut self) {
        self.ready.clear();
        self.contended.clear();
        self.priority = None;
        for (held, _) in std::mem::take(&mut self.held) {
            self.history.unpin(held.snapshot);
        }
    }

    /// Logs a staged commit's changes, which charge `bytes`.
    pub fn staged(&mut self, changes: Arc<[Change]>, bytes: usize) {
        self.history.record(changes, bytes);
    }
}

impl Actor {
    /// Starts executions on idle mutation workers: one contended mutation at a time, ahead of the rest, and fresh ones
    /// while the results held and the other executions running, which may be held, are fewer than the workers.
    pub(super) fn dispatch_mutations(&mut self) {
        if self.failure.is_some() {
            return;
        }
        while self.writers.idle() {
            let contended = self.occ.priority.is_none() && !self.occ.contended.is_empty();
            let next = if contended {
                self.occ.contended.pop_front()
            } else if self.occ.held.len() + self.running_unprioritized() < self.writers.count() {
                self.occ.ready.pop_front()
            } else {
                None
            };
            let Some(operation) = next else {
                break;
            };
            self.execute(operation, contended);
        }
    }

    /// Executions running other than the priority one.
    fn running_unprioritized(&self) -> usize {
        self.writers.busy() - usize::from(self.occ.priority.is_some())
    }

    fn execute(&mut self, operation: String, contended: bool) {
        let Some(mut mutation) = self.mutations.remove(&operation) else {
            return;
        };
        if mutation.state != State::Ready {
            self.mutations.insert(operation, mutation);
            return;
        }
        let resolved = if mutation.waiters.iter().all(|reply| reply.cancellation.is_cancelled()) {
            Err(Error::Cancelled)
        } else {
            mutation.context.as_ref().ok_or(Error::Invalid("operation not prepared")).and_then(|context| {
                Ok((self.resolve(&mutation.call, Mode::Mutation)?, context.timestamp, context.seed))
            })
        };
        let (function, timestamp, seed) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => return mutation.fail(&error),
        };
        self.occ.issued += 1;
        let execution = self.occ.issued;
        let snapshot = self.occ.history.pin();
        let ticket = Ticket::Mutation { operation: operation.clone(), execution, snapshot, timestamp, seed };
        let task = self.read(ticket, mutation.call.clone(), function, self.view.clone(), self.writers.stopping());
        if self.writers.send(task).is_err() {
            self.occ.history.unpin(snapshot);
            mutation.fail(&Error::Closed);
            if !self.writers.alive() {
                self.fail(&Error::Closed);
            }
            return;
        }
        mutation.executions += 1;
        mutation.state = State::Running(execution);
        if contended {
            let retained = mutation.contended.take().unwrap_or_else(|| Retained::new(Dependencies::default()));
            self.occ.priority = Some((execution, retained));
        }
        self.mutations.insert(operation, mutation);
    }

    /// Validates a result, or holds it while the priority execution runs if it would change what that read. Once the
    /// priority execution is validated, so are the results it held, in arrival order.
    pub(super) fn executed(&mut self, executed: Executed) {
        let priority = self.occ.priority.as_ref().is_some_and(|(execution, _)| *execution == executed.execution);
        let current = self
            .mutations
            .get(&executed.operation)
            .is_some_and(|mutation| mutation.state == State::Running(executed.execution));
        if !current {
            self.occ.history.unpin(executed.snapshot);
        } else if !priority && self.holds(&executed) {
            self.hold(executed);
        } else {
            self.validate(executed);
        }
        if priority {
            self.occ.priority = None;
            while !self.occ.held.is_empty() {
                let (held, _) = self.occ.held.remove(0);
                self.validate(held);
            }
        }
    }

    /// Holds a result, which retains its execution and reads until it is validated.
    fn hold(&mut self, executed: Executed) {
        if let Some(mutation) = self.mutations.get_mut(&executed.operation) {
            mutation.state = State::Held;
        }
        let bytes = executed.result.as_ref().map_or(0, execution_bytes) + executed.reads.bytes();
        self.occ.held.push((executed, bytes));
    }

    /// Whether a contended execution is running and `executed`'s effective writes, as staging would produce them,
    /// would change what its mutation read before. A result whose writes can't be merged or compared is held too,
    /// because merging can fail here on a migration deadline that staging then meets, and its write would invalidate
    /// the priority execution; it stages or fails when validated.
    fn holds(&mut self, executed: &Executed) -> bool {
        let (Some(_), Ok(execution)) = (&self.occ.priority, &executed.result) else {
            return false;
        };
        let Some(deployment) = self.mutations.get(&executed.operation).map(|mutation| mutation.call.deployment.clone())
        else {
            return false;
        };
        let Ok(writes) = self.effective_writes(&deployment, execution.writes.clone(), execution.value.len()) else {
            return true;
        };
        let Ok(changes) = self.view.changes(&writes) else {
            return true;
        };
        self.occ.priority.as_ref().is_some_and(|(_, retained)| retained.reads.affected(&changes))
    }

    /// Stages a result whose reads still hold, runs a conflicting one again, and replies to a failed one.
    fn validate(&mut self, executed: Executed) {
        let Executed { operation, snapshot, result, reads, .. } = executed;
        let conflicts = self.occ.history.conflicts(snapshot, &reads);
        self.occ.history.unpin(snapshot);
        let Some(mut mutation) = self.mutations.remove(&operation) else {
            return;
        };
        let mut execution = match result {
            Ok(execution) => execution,
            Err(error) => return mutation.fail(&error),
        };
        if conflicts {
            if mutation.executions >= MAX_EXECUTIONS {
                return mutation.fail(&Limit::Contention.exceeded());
            }
            mutation.contended = Some(Retained::new(reads));
            mutation.wait(State::Ready);
            self.occ.contended.push_back(operation.clone());
            self.mutations.insert(operation, mutation);
            return;
        }
        let logs = std::mem::take(&mut execution.logs);
        crate::evaluate::log(&mutation.call, logs, &self.actions.effects.secrets);
        match self.stage(&mutation, execution) {
            Ok(()) => {
                mutation.wait(State::Staged);
                self.mutations.insert(operation, mutation);
            }
            Err(error) => mutation.fail(&error),
        }
    }
}

#[cfg(test)]
mod tests;
