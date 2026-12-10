//! Admission limits. New work is refused once queued work of its kind waits too long
//! or a memory budget runs out, and each refusal names its limit.
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use crate::{Error, Result};

/// Longest wait queued work may reach before new work of the same kind is refused.
pub(crate) const QUEUE_WAIT: Duration = Duration::from_millis(500);
/// Admitted requests, including replies waiting for durability, charge their input plus this.
pub(crate) const REQUEST_OVERHEAD: usize = 1024;
/// The heap limit of each function's instance, which each live action reserves from the live-action budget when it
/// runs in process.
pub const ACTION_HEAP_BYTES: usize = chunk_contract::MODULE_HEAP_BYTES;
/// What each live action reserves when it runs on a function runner: its inputs, effects and results in flight.
pub(crate) const REMOTE_ACTION_BYTES: usize = 1024 * 1024;
/// The memory figure budgets come from when neither a configured limit nor the machine's memory is known.
const UNKNOWN_MEMORY: usize = 2 * 1024 * 1024 * 1024;
const MIB: usize = 1024 * 1024;
/// One mutation may write 8 MiB and replace as much, plus its input and result.
const MUTATION_FLOOR: usize = 20 * MIB;

/// The memory budgets of one environment's backend, each a share of one memory figure with a low floor. Together the
/// shares take 39/64 of the figure, so the process's own heap, buffers and allocator overhead fit in the rest.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budgets {
    /// Admitted requests and replies waiting for durability: 1/16, at least 4 MiB.
    pub requests: usize,
    /// Admitted mutations plus staged writes, results and replaced values: 1/16, at least 20 MiB.
    pub mutations: usize,
    /// Subscribed calls and their latest results: 1/8, at least 8 MiB.
    pub subscriptions: usize,
    /// Live actions: 1/8. Each reserves its heap in process or [`REMOTE_ACTION_BYTES`] on a runner, and one always fits.
    pub actions: usize,
    /// Outgoing sync messages, from encoding until the transport frees them: 1/16, at least 4 MiB.
    pub sends: usize,
    /// Retained action outcomes, live actions and prepared action identities: 1/32, at least 2 MiB.
    pub retained: usize,
    /// Commits kept to validate running mutations, before they collapse to tables: 1/64, at least 1 MiB.
    pub history: usize,
    /// Commits a subscription batch logs in full: 1/64, at least 1 MiB.
    pub recent: usize,
    /// Scheduled job records the store keeps, which the backend holds in memory: 1/32, at least 2 MiB.
    pub jobs: usize,
    /// System writes queued for the commit thread: 1/64, at least 1 MiB.
    pub system: usize,
    /// SQLite's page caches across the store's connections: 1/16, at least 2 MiB.
    pub cache: usize,
}

impl Budgets {
    #[must_use]
    pub fn new(memory: usize) -> Self {
        let share = |sixty_fourths: usize, floor: usize| (memory / 64 * sixty_fourths).max(floor);
        Self {
            requests: share(4, 4 * MIB),
            mutations: share(4, MUTATION_FLOOR),
            subscriptions: share(8, 8 * MIB),
            actions: share(8, 0),
            sends: share(4, 4 * MIB),
            retained: share(2, 2 * MIB),
            history: share(1, MIB),
            recent: share(1, MIB),
            jobs: share(2, 2 * MIB),
            system: share(1, MIB),
            cache: share(4, 2 * MIB),
        }
    }

    /// Budgets from the lowest of `configured`, the machine's memory and the process's cgroup limit, or 2 GiB when
    /// none is known.
    #[must_use]
    pub fn detect(configured: Option<usize>) -> Self {
        let machine = machine_memory(|path| std::fs::read_to_string(path));
        Self::new(configured.into_iter().chain(machine).min().unwrap_or(UNKNOWN_MEMORY))
    }

    /// The budgets tests run with: those of a 2 GiB machine.
    #[cfg(test)]
    pub(crate) fn testing() -> Self {
        Self::new(2 * 1024 * MIB)
    }

    /// The job records the store keeps: one per 2 KiB of [`Self::jobs`], at most 20,000.
    #[must_use]
    pub fn job_limits(&self) -> chunk_store::JobLimits {
        chunk_store::JobLimits { jobs: (self.jobs / 2048).min(20_000), bytes: self.jobs }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Limit {
    #[error("requests waited over 500 ms for the engine thread")]
    EngineQueue,
    #[error("queries waited over 500 ms for a read engine")]
    ReadQueue,
    #[error("mutations waited over 500 ms to prepare, execute or commit")]
    CommitQueue,
    #[error("admitted requests reached their memory budget")]
    RequestMemory,
    #[error("pending mutations reached their memory budget")]
    MutationMemory,
    #[error("subscriptions reached their memory budget")]
    SubscriptionMemory,
    #[error("live actions reached their engine heap budget and queued actions filled the queue or waited over 500 ms")]
    ActionMemory,
    #[error("outgoing sync messages reached their memory budget")]
    SendMemory,
    #[error("live actions and prepared action identities reached their retention budget")]
    Retention,
    #[error("scheduled jobs reached the store's job budget; retry once jobs finish or expire")]
    Jobs,
    #[error("queued system writes reached their memory budget")]
    SystemMemory,
    #[error("the log is not reaching object storage fast enough; retry once uploads catch up")]
    Durability,
    #[error("a mutation conflicted with concurrent commits on each of its executions")]
    Contention,
}

impl Limit {
    pub(crate) fn exceeded(self) -> Error {
        Error::Overloaded(self)
    }
}

/// The machine's memory bounded by the process's cgroup limit, given a reader for `/proc` and the cgroup files.
pub(crate) fn machine_memory(read: impl Fn(&Path) -> io::Result<String>) -> Option<usize> {
    let proc = |path: &str| read(Path::new(path)).ok();
    let meminfo = proc("/proc/meminfo")?;
    let total = meminfo.lines().find_map(|line| line.strip_prefix("MemTotal:"))?.trim().strip_suffix(" kB")?;
    let total = total.parse::<usize>().ok()?.checked_mul(1024)?;
    let limit = cgroup_limit(&proc("/proc/self/mountinfo")?, &proc("/proc/self/cgroup")?, &read)?;
    Some(limit.min(total))
}

/// The lowest memory limit on the process's cgroup or any ancestor visible through its memory controller's mounts,
/// given `/proc/self/mountinfo`, `/proc/self/cgroup` and a reader for the mounted files. The controller is the v1
/// memory hierarchy when the process has one, and otherwise the v2 hierarchy. `usize::MAX` means no visible level
/// limits memory; `None` means the controller, the process's group or a limit couldn't be resolved. A missing file is
/// unresolved, as when the group was removed after the process left it, unless it's a v2 group without memory
/// interface files: the hierarchy's root, or a group whose parent doesn't enable the memory controller.
fn cgroup_limit(mountinfo: &str, groups: &str, read: impl Fn(&Path) -> io::Result<String>) -> Option<usize> {
    let membership = |member: fn(&str) -> bool| {
        groups.lines().find_map(|line| {
            let mut fields = line.splitn(3, ':');
            let (_, controllers, path) = (fields.next()?, fields.next()?, fields.next()?);
            member(controllers).then_some(path)
        })
    };
    let v1_path = membership(|controllers| controllers.split(',').any(|name| name == "memory"));
    let v1 = v1_path.is_some();
    let path = v1_path.or_else(|| membership(str::is_empty));
    let mounts: Vec<_> = mountinfo
        .lines()
        .filter_map(|line| {
            // `id parent device root mount-point options [optional...] - type source super-options`
            let (mount, filesystem) = line.split_once(" - ")?;
            let mut mount = mount.split(' ').skip(3);
            let (root, point) = (unescape(mount.next()?), unescape(mount.next()?));
            let mut filesystem = filesystem.split(' ');
            let memory_v1 = match (filesystem.next()?, filesystem.nth(1)?) {
                ("cgroup2", _) => false,
                ("cgroup", options) if options.split(',').any(|option| option == "memory") => true,
                _ => return None,
            };
            Some((memory_v1, root, point))
        })
        .collect();
    let Some(path) = path else {
        return mounts.is_empty().then_some(usize::MAX);
    };
    let file = if v1 { "memory.limit_in_bytes" } else { "memory.max" };
    // `cgroup.controllers` exists on every v2 group and `cgroup.type` on every one but the root.
    let uncontrolled = |directory: &Path| {
        read(&directory.join("cgroup.controllers")).is_ok_and(|controllers| {
            !controllers.split_whitespace().any(|name| name == "memory")
                || read(&directory.join("cgroup.type")).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        })
    };
    let limit_at = |directory: &Path| match read(&directory.join(file)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !v1 && uncontrolled(directory) => Some(usize::MAX),
        file => parse_limit(file),
    };
    let (mut exposed, mut lowest) = (false, usize::MAX);
    for (_, root, point) in mounts.iter().filter(|(memory_v1, ..)| *memory_v1 == v1) {
        // The mount exposes the hierarchy below `root`; the process's group must lie within it.
        let relative = path.strip_prefix(root.trim_end_matches('/'));
        let Some(relative) = relative.filter(|relative| relative.is_empty() || relative.starts_with('/')) else {
            continue;
        };
        let mut directory = PathBuf::from(point);
        let mut limit = limit_at(&directory)?;
        for component in relative.split('/').filter(|component| !component.is_empty()) {
            if component == ".." {
                return None;
            }
            directory.push(component);
            limit = limit.min(limit_at(&directory)?);
        }
        if v1 {
            // Covers ancestors above the mount's root, which a subtree mount hides.
            let stat = read(&directory.join("memory.stat")).map(|stat| {
                stat.lines()
                    .find_map(|line| line.strip_prefix("hierarchical_memory_limit "))
                    .unwrap_or_default()
                    .to_owned()
            });
            limit = limit.min(parse_limit(stat)?);
        }
        (exposed, lowest) = (true, lowest.min(limit));
    }
    exposed.then_some(lowest)
}

/// Decodes the octal escapes mountinfo writes for spaces, tabs, newlines and backslashes in paths.
fn unescape(field: &str) -> String {
    field.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// A limit file's bytes; `usize::MAX` when it's unlimited, and `None` when it can't be read or parsed.
fn parse_limit(file: io::Result<String>) -> Option<usize> {
    match file.ok()?.trim() {
        "max" => Some(usize::MAX),
        bytes => Some(usize::try_from(bytes.parse::<u64>().ok()?).unwrap_or(usize::MAX)),
    }
}

/// Wait for the engine thread, shared by request admission and the engine.
#[derive(Default)]
pub(crate) struct EngineQueue {
    queued: AtomicUsize,
    /// Nanoseconds the most recently dequeued request waited.
    wait: AtomicU64,
}

impl EngineQueue {
    pub fn enter(&self) -> Result<()> {
        let waited = Duration::from_nanos(self.wait.load(Ordering::Relaxed));
        if self.queued.load(Ordering::Relaxed) != 0 && waited > QUEUE_WAIT {
            return Err(Limit::EngineQueue.exceeded());
        }
        self.queued.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Undoes `enter` for a request that never reached the queue.
    pub fn leave(&self) {
        self.queued.fetch_sub(1, Ordering::Relaxed);
    }

    pub fn dequeued(&self, admitted: Instant) {
        let waited = u64::try_from(admitted.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.wait.store(waited, Ordering::Relaxed);
        self.leave();
    }
}
