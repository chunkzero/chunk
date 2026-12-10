//! The environment's native system module writes its reserved tables through a priority lane
//! on the commit thread: each durable write takes queued system commits ahead of app commits.

use std::{
    collections::{HashSet, VecDeque},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use chunk_store::{DatabaseSchema, Epoch, Revision, Snapshot, Write, is_system_table};

use crate::{Backend, Error, Limit, Result, commit::Job};

/// Operation IDs of system commits start with this; app operation IDs may not.
pub(crate) const OPERATION_PREFIX: &str = "chunk/";

/// Computes a system commit's writes from the revision it commits at.
pub(crate) type Writes = Box<dyn FnOnce(Revision) -> Result<Vec<Write>> + Send>;

pub(crate) enum SystemJob {
    Open { schema: DatabaseSchema, reply: mpsc::SyncSender<Result<Snapshot>> },
    Commit { writes: Writes, reply: mpsc::SyncSender<Result<Revision>> },
}

/// System jobs waiting for the commit thread, which drains them before each durable write.
pub(crate) struct Lane {
    queue: Mutex<Queue>,
    /// Bytes queued commits may declare, beyond the first one queued.
    budget: usize,
    epoch: OnceLock<Epoch>,
    stopped: AtomicBool,
    /// Scopes held by a [`ScopeLock`].
    scopes: Mutex<HashSet<String>>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<SystemJob>,
    /// What the queued commits declared they hold.
    bytes: usize,
    /// Wakes an idle commit thread; `None` until it starts and after it stops.
    wake: Option<mpsc::SyncSender<Job>>,
}

impl Lane {
    pub fn new(budget: usize) -> Self {
        Self {
            queue: Mutex::default(),
            budget,
            epoch: OnceLock::new(),
            stopped: AtomicBool::new(false),
            scopes: Mutex::default(),
        }
    }

    pub fn start(&self, wake: mpsc::SyncSender<Job>, epoch: Epoch) {
        let _ = self.epoch.set(epoch);
        if let Ok(mut queue) = self.queue.lock() {
            queue.wake = Some(wake);
        }
    }

    /// Queues `job`, which holds `bytes`, unless queued jobs already hold the lane's budget. An empty lane takes any job.
    fn submit(&self, job: SystemJob, bytes: usize) -> Result<()> {
        let mut queue = self.queue.lock().map_err(|_| Error::Closed)?;
        if !queue.jobs.is_empty() && queue.bytes.saturating_add(bytes) > self.budget {
            return Err(Limit::SystemMemory.exceeded());
        }
        let wake = queue.wake.as_ref().ok_or(Error::Closed)?;
        // A full queue already guarantees the commit thread drains the lane again.
        if let Err(mpsc::TrySendError::Disconnected(_)) = wake.try_send(Job::Wake) {
            return Err(Error::Closed);
        }
        queue.jobs.push_back(job);
        queue.bytes += bytes;
        Ok(())
    }

    pub fn take(&self) -> Vec<SystemJob> {
        self.queue
            .lock()
            .map(|mut queue| {
                queue.bytes = 0;
                queue.jobs.drain(..).collect()
            })
            .unwrap_or_default()
    }

    /// Marks later system writes as unable to commit.
    pub fn fail(&self) {
        self.stopped.store(true, Ordering::Release);
    }

    /// Refuses further jobs and fails queued ones as closed.
    pub fn close(&self) {
        self.fail();
        if let Ok(mut queue) = self.queue.lock() {
            queue.wake = None;
            queue.jobs.clear();
            queue.bytes = 0;
        }
    }
}

/// Writes the environment's system tables, ahead of queued app commits. Apps can neither
/// read nor write these tables. Holding a handle keeps the backend running.
#[derive(Clone)]
pub struct System {
    _backend: Backend,
    lane: Arc<Lane>,
}

impl System {
    pub(crate) fn new(backend: Backend, lane: Arc<Lane>) -> Self {
        Self { _backend: backend, lane }
    }

    /// The store's epoch, fixed while the backend runs.
    #[must_use]
    pub fn epoch(&self) -> Epoch {
        self.lane.epoch.get().copied().unwrap_or_default()
    }

    /// Whether the commit pipeline failed or stopped, so no system write can commit again.
    #[must_use]
    pub fn stopped(&self) -> bool {
        self.lane.stopped.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.lane.queue.lock().map_or(0, |queue| queue.jobs.len())
    }

    /// Holds `scope` exclusively on this backend until the returned lock drops, so one writer at a time owns the
    /// system rows it names.
    /// # Errors
    /// Reports a scope another lock on this backend holds.
    pub fn lock_scope(&self, scope: &str) -> Result<ScopeLock> {
        let mut scopes = self.lane.scopes.lock().map_err(|_| Error::Closed)?;
        if !scopes.insert(scope.to_owned()) {
            return Err(Error::Invalid("system scope is already locked"));
        }
        Ok(ScopeLock { lane: self.lane.clone(), scope: scope.to_owned() })
    }

    /// Additively installs `schema`'s system tables, then reads the store.
    /// Blocks until the commit thread replies.
    /// # Errors
    /// Rejects tables outside the system prefix and incompatible changes, and reports a
    /// stopped or failed pipeline.
    pub fn open(&self, schema: DatabaseSchema) -> Result<Snapshot> {
        if !schema.keys().all(|table| is_system_table(table)) {
            return Err(Error::Invalid("system schema declares an app table"));
        }
        let (reply, result) = mpsc::sync_channel(1);
        self.lane.submit(SystemJob::Open { schema, reply }, 0)?;
        result.recv().map_err(|_| Error::Closed)?
    }

    /// Commits the writes `writes` returns as one commit in the next durable write, ahead of queued app commits,
    /// and returns its revision. `bytes` is what `writes` holds until then, charged against the lane's memory budget.
    /// The commit thread calls `writes` with that revision, so it must be cheap and must not block. Blocks until the
    /// commit is durable.
    /// # Errors
    /// Refuses the commit with [`Limit::SystemMemory`] while queued system commits hold the lane's budget. Rejects
    /// it when `writes` fails, panics or writes outside system tables. Reports rejected commits, and a stopped or
    /// failed pipeline, after which the outcome may be unknown.
    pub fn commit(
        &self,
        bytes: usize,
        writes: impl FnOnce(Revision) -> Result<Vec<Write>> + Send + 'static,
    ) -> Result<Revision> {
        let writes: Writes = Box::new(move |revision| {
            let writes = catch_unwind(AssertUnwindSafe(move || writes(revision)))
                .map_err(|_| Error::Invalid("system commit writes panicked"))??;
            if !writes.iter().all(|write| is_system_table(&write.key.table)) {
                return Err(Error::Invalid("system commit writes an app table"));
            }
            Ok(writes)
        });
        let (reply, result) = mpsc::sync_channel(1);
        self.lane.submit(SystemJob::Commit { writes, reply }, bytes)?;
        result.recv().map_err(|_| Error::Closed)?
    }
}

/// An exclusive hold on a scope of system rows, released on drop.
pub struct ScopeLock {
    lane: Arc<Lane>,
    scope: String,
}

impl Drop for ScopeLock {
    fn drop(&mut self) {
        if let Ok(mut scopes) = self.lane.scopes.lock() {
            scopes.remove(&self.scope);
        }
    }
}
