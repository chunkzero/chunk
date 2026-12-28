use std::{
    cell::Cell,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError},
    time::{Duration, Instant, SystemTime},
};

use rusqlite::{Connection, OpenFlags};

use super::{Ended, Remote, Replication, Shared, segment};
use crate::{Error, Result, sqlite::log};

const SEGMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub(super) struct Uploader {
    path: PathBuf,
    connection: Connection,
    replication: Replication,
    epoch: u64,
    shared: Arc<Shared>,
    /// Whether this epoch has a snapshot in storage.
    based: bool,
    /// The last sequence this epoch's objects contain, including uploads whose ownership check failed. Segments start
    /// after it, so none reaches back before a snapshot, where a restore doesn't look.
    stored: u64,
    /// Segments and their bytes uploaded since this epoch's latest snapshot.
    segments: usize,
    bytes: u64,
    /// Set by a snapshot, whose upload may supersede older objects.
    prune_due: bool,
    /// Superseded objects left to delete, last first, one per idle turn.
    expired: Vec<String>,
    /// When ownership was last checked in object storage.
    checked: Cell<Instant>,
    /// Bytes the upload rate allows now, negative while uploads owe it, and when they were last refilled.
    tokens: i128,
    refilled: Instant,
}

enum Work {
    Upload { through: u64 },
    CheckOwnership,
    Delete,
}

impl Uploader {
    pub fn new(
        path: PathBuf,
        replication: Replication,
        epoch: u64,
        remote: &Remote,
        shared: Arc<Shared>,
    ) -> Result<Self> {
        let connection =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        let (segments, bytes) = remote.since_snapshot(epoch);
        let stored = shared.uploaded();
        shared.lock().lag = log_bytes(&connection, stored, u64::MAX)?;
        Ok(Self {
            path,
            connection,
            replication,
            epoch,
            shared,
            based: remote.base(epoch).is_some(),
            stored,
            segments,
            bytes,
            prune_due: false,
            expired: Vec::new(),
            checked: Cell::new(Instant::now()),
            tokens: 0,
            refilled: Instant::now(),
        })
    }

    pub fn run(mut self) {
        let shared = self.shared.clone();
        let _exit = Exit(&shared);
        self.queue_expired();
        let mut backoff = Duration::from_secs(1);
        while let Some(work) = self.wait() {
            let target = match work {
                Work::Upload { through } => through,
                Work::Delete => {
                    self.delete_expired();
                    continue;
                }
                Work::CheckOwnership => {
                    // Transient failures are retried after another interval.
                    if matches!(self.fence(), Err(Error::Fenced)) {
                        shared.fence();
                        return;
                    }
                    continue;
                }
            };
            // Progress counts only once no newer epoch claimed the environment by
            // the end of the upload, so a flush never reports superseded objects.
            let previous = shared.uploaded();
            let result = self.fence().and_then(|()| self.upload(target)).and_then(|reached| {
                self.fence()?;
                Ok((reached, log_bytes(&self.connection, previous, reached)?))
            });
            let error = match result {
                Ok((reached, bytes)) => {
                    self.advance(reached, bytes);
                    if std::mem::take(&mut self.prune_due) {
                        self.queue_expired();
                    }
                    backoff = Duration::from_secs(1);
                    continue;
                }
                Err(Error::Fenced) => {
                    shared.fence();
                    return;
                }
                Err(error) => error,
            };
            tracing::warn!(%error, retry_in = ?backoff, "log upload to object storage failed");
            let mut state = shared.lock();
            state.failures += 1;
            state.error = error.to_string();
            shared.changed.notify_all();
            let (state, _) = shared
                .changed
                .wait_timeout_while(state, backoff, |state| !state.stop)
                .unwrap_or_else(PoisonError::into_inner);
            drop(state);
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    /// Waits until an ownership check or a batch is due, or else an expired
    /// object remains, so deletions never hold up the other two.
    fn wait(&self) -> Option<Work> {
        let mut state = self.shared.lock();
        loop {
            if state.stop || state.ended.is_some() {
                return None;
            }
            let check = self.replication.fence_interval.saturating_sub(self.checked.get().elapsed());
            if check.is_zero() {
                return Some(Work::CheckOwnership);
            }
            let mut timeout = check;
            if state.committed > state.uploaded {
                let waited = state.pending_since.map_or(self.replication.batch_delay, |since| since.elapsed());
                if state.flush
                    || state.pending_bytes >= self.replication.batch_bytes
                    || waited >= self.replication.batch_delay
                {
                    return Some(Work::Upload { through: state.committed });
                }
                timeout = timeout.min(self.replication.batch_delay.saturating_sub(waited));
            }
            if !self.expired.is_empty() {
                return Some(Work::Delete);
            }
            state = self.shared.changed.wait_timeout(state, timeout).unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    /// Fails with [`Error::Fenced`] once a newer epoch is claimed.
    fn fence(&self) -> Result<()> {
        self.checked.set(Instant::now());
        if super::fenced(self.replication.storage.as_ref(), self.epoch)? { Err(Error::Fenced) } else { Ok(()) }
    }

    /// Uploads entries through `target` and returns the last sequence stored.
    fn upload(&mut self, target: u64) -> Result<u64> {
        if !self.based
            || self.segments >= self.replication.snapshot_segments
            || self.bytes >= self.replication.snapshot_bytes
        {
            return self.snapshot();
        }
        while self.stored < target {
            let entries = self.read(self.stored, target)?;
            // A missing entry means writes made without the log; only a snapshot carries them.
            if !entries.iter().zip(self.stored + 1..).all(|((sequence, _), expected)| *sequence == expected)
                || entries.is_empty()
            {
                return self.snapshot();
            }
            let last = entries.last().map_or(self.stored, |(sequence, _)| *sequence);
            let segment = segment::encode(self.epoch, entries.iter().map(|(_, entry)| entry.as_slice()))?;
            let size = segment.len() as u64;
            self.pace(segment.len());
            self.replication.storage.put(&segment::segment_key(self.epoch, self.stored + 1, last), segment)?;
            self.segments += 1;
            self.bytes += size;
            self.stored = last;
        }
        Ok(self.stored)
    }

    /// Reads entries after `after`, stopping at `through` or about one segment.
    fn read(&self, after: u64, through: u64) -> Result<Vec<(u64, Vec<u8>)>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT sequence, entry FROM _chunk_log WHERE sequence > ?1 AND sequence <= ?2 ORDER BY sequence",
        )?;
        let mut rows = statement.query([after, through])?;
        let (mut entries, mut bytes) = (Vec::new(), 0);
        while bytes < SEGMENT_BYTES {
            let Some(row) = rows.next()? else { break };
            let entry: Vec<u8> = row.get(1)?;
            bytes += entry.len();
            entries.push((row.get(0)?, entry));
        }
        Ok(entries)
    }

    fn snapshot(&mut self) -> Result<u64> {
        let copy = super::sibling(&self.path, "snapshot");
        let _ = fs::remove_file(&copy);
        let result = self.upload_snapshot(&copy);
        let _ = fs::remove_file(&copy);
        let sequence = result?;
        self.based = true;
        self.stored = sequence;
        self.segments = 0;
        self.bytes = 0;
        self.prune_due = true;
        Ok(sequence)
    }

    /// Queues superseded objects for deletion on a best-effort basis; a later
    /// snapshot or open retries whatever is left.
    fn queue_expired(&mut self) {
        let Ok(objects) = self.replication.storage.list("epochs") else { return };
        let expired = super::prune::expired(&objects, self.replication.retention, SystemTime::now());
        self.expired = expired.into_iter().rev().map(str::to_owned).collect();
    }

    fn delete_expired(&mut self) {
        if let Some(key) = self.expired.pop()
            && self.replication.storage.delete(&key).is_err()
        {
            self.expired.clear();
        }
    }

    fn upload_snapshot(&mut self, copy: &Path) -> Result<u64> {
        let name = copy.to_str().ok_or(Error::Invalid("database path is not UTF-8"))?;
        super::create_private(copy)?;
        self.connection.execute("VACUUM INTO ?1", [name])?;
        let database = Connection::open(copy)?;
        database.pragma_update(None, "journal_mode", "DELETE")?;
        database.execute("DELETE FROM _chunk_log", [])?;
        let epoch = log::epoch(&database)?;
        let (sequence, _) = log::position(&database)?;
        database.close().map_err(|(_, error)| error)?;
        if epoch != self.epoch {
            return Err(Error::Corrupt("snapshot epoch changed"));
        }
        let (storage, part_bytes) = (self.replication.storage.clone(), self.replication.part_bytes);
        let key = segment::snapshot_key(self.epoch, sequence);
        let mut file = fs::File::open(copy)?;
        let mut parts = std::iter::from_fn(|| {
            let mut part = Vec::with_capacity(part_bytes);
            match (&mut file).take(part_bytes as u64).read_to_end(&mut part) {
                Ok(0) => None,
                Ok(read) => {
                    self.replication.opening.step();
                    self.pace(read);
                    Some(Ok(part))
                }
                Err(error) => Some(Err(error)),
            }
        });
        storage.put_parts(&key, &mut parts)?;
        Ok(sequence)
    }

    /// Takes `bytes` from the upload rate's bucket, waiting while it owes, unless a flush or stop is waiting.
    fn pace(&mut self, bytes: usize) {
        let Some(rate) = self.replication.upload_rate.map(i128::from) else { return };
        let now = Instant::now();
        let refill = i128::try_from(now.duration_since(self.refilled).as_nanos()).unwrap_or(i128::MAX) * rate / NANOS;
        self.refilled = now;
        self.tokens = self.tokens.saturating_add(refill).min(rate) - i128::try_from(bytes).unwrap_or(i128::MAX);
        if self.tokens >= 0 {
            return;
        }
        let wait = Duration::from_nanos(u64::try_from(-self.tokens * NANOS / rate).unwrap_or(u64::MAX));
        let state = self.shared.lock();
        let _ = self.shared.changed.wait_timeout_while(state, wait, |state| !state.stop && !state.flush);
    }

    /// Records the upload through `sequence`, which took `bytes` of log entries off the lag.
    fn advance(&self, sequence: u64, bytes: u64) {
        let mut state = self.shared.lock();
        if sequence > state.uploaded {
            state.lag = state.lag.saturating_sub(bytes);
        }
        state.uploaded = state.uploaded.max(sequence);
        state.pending_bytes = 0;
        if state.uploaded >= state.committed {
            state.pending_since = None;
            state.flush = false;
        } else {
            state.pending_since = Some(Instant::now());
        }
        self.shared.changed.notify_all();
    }
}

const NANOS: i128 = 1_000_000_000;

/// The bytes of the log entries after `after` through `through`.
fn log_bytes(connection: &Connection, after: u64, through: u64) -> Result<u64> {
    let through = i64::try_from(through).unwrap_or(i64::MAX);
    Ok(connection.query_row(
        "SELECT coalesce(sum(length(entry)), 0) FROM _chunk_log WHERE sequence > ?1 AND sequence <= ?2",
        rusqlite::params![after, through],
        |row| row.get(0),
    )?)
}

struct Exit<'a>(&'a Shared);

impl Drop for Exit<'_> {
    fn drop(&mut self) {
        self.0.lock().ended.get_or_insert(Ended::Stopped);
        self.0.changed.notify_all();
    }
}
