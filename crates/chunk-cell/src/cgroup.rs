//! Each core's cgroup v2, below the agent's own: `<base>/agent` holds the agent and `<base>/cores/<environment>` each
//! core, since a cgroup that limits its children can't hold processes itself.

use chunk_management::v1::CoreLimits;
use rustix::io::Errno;
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const ROOT: &str = "/sys/fs/cgroup";
const CONTROLLERS: &str = "+memory +cpu +pids";
const MIB: u64 = 1024 * 1024;
/// Threads a core may run: its runtime's workers, its blocking pool and SQLite's.
const PIDS_MAX: u32 = 1024;
const CPU_PERIOD_MICROS: u64 = 100_000;

pub(crate) struct Cgroups {
    cores: PathBuf,
}

impl Cgroups {
    /// Moves the agent into its own leaf, enables the memory, CPU and pids controllers for its cores, and kills the
    /// cores an earlier run of the agent left.
    /// # Errors
    /// Reports a cgroup tree the agent can't use, such as a read-only one in an unprivileged container.
    pub(crate) fn setup() -> io::Result<Self> {
        let membership = fs::read_to_string("/proc/self/cgroup")?;
        let own = membership
            .lines()
            .find_map(|line| line.strip_prefix("0::"))
            .ok_or_else(|| io::Error::other("no cgroup v2 membership"))?;
        let own = Path::new(ROOT).join(own.trim_start_matches('/'));
        let base = if own.ends_with("agent") { own.parent().unwrap_or(&own).to_owned() } else { own };
        let controllers = fs::read_to_string(base.join("cgroup.controllers"))?;
        for controller in ["memory", "cpu", "pids"] {
            if !controllers.split_whitespace().any(|available| available == controller) {
                return Err(io::Error::other(format!("the {controller} controller isn't available")));
            }
        }
        let agent = base.join("agent");
        create(&agent)?;
        // Every process left in the base, the agent's included, moves to its leaf.
        for pid in fs::read_to_string(base.join("cgroup.procs"))?.lines() {
            match fs::write(agent.join("cgroup.procs"), pid) {
                Err(error) if Errno::from_io_error(&error) != Some(Errno::SRCH) => return Err(error),
                _ => {}
            }
        }
        fs::write(base.join("cgroup.subtree_control"), CONTROLLERS)?;
        let cores = base.join("cores");
        create(&cores)?;
        fs::write(cores.join("cgroup.subtree_control"), CONTROLLERS)?;
        let cgroups = Self { cores };
        for entry in fs::read_dir(&cgroups.cores)?.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                tracing::warn!(cgroup = %entry.path().display(), "killing a core an earlier agent left");
                cgroups.remove(&entry.file_name().to_string_lossy())?;
            }
        }
        Ok(cgroups)
    }

    /// Creates `environment`'s cgroup if needed and applies `limits`.
    pub(crate) fn prepare(&self, environment: &str, limits: &CoreLimits) -> io::Result<PathBuf> {
        let cgroup = self.cores.join(environment);
        create(&cgroup)?;
        let (max, high) = match limits.memory_mib {
            0 => ("max".to_owned(), "max".to_owned()),
            mib => ((mib * MIB).to_string(), (mib * MIB / 10 * 9).to_string()),
        };
        fs::write(cgroup.join("memory.max"), max)?;
        fs::write(cgroup.join("memory.high"), high)?;
        // Without swap accounting the file is missing, and there's no swap to limit.
        _ = fs::write(cgroup.join("memory.swap.max"), "0");
        let weight = if limits.cpu_weight == 0 { 100 } else { limits.cpu_weight.clamp(1, 10_000) };
        fs::write(cgroup.join("cpu.weight"), weight.to_string())?;
        let quota = match limits.cpu_max_millicpus {
            0 => "max".to_owned(),
            millicpus => (u64::from(millicpus) * CPU_PERIOD_MICROS / 1000).max(1000).to_string(),
        };
        fs::write(cgroup.join("cpu.max"), format!("{quota} {CPU_PERIOD_MICROS}"))?;
        fs::write(cgroup.join("pids.max"), PIDS_MAX.to_string())?;
        Ok(cgroup)
    }

    /// How often the kernel killed a process of `environment`'s cgroup for its memory.
    pub(crate) fn oom_kills(&self, environment: &str) -> u64 {
        let events = fs::read_to_string(self.cores.join(environment).join("memory.events")).unwrap_or_default();
        events.lines().find_map(|line| line.strip_prefix("oom_kill ")?.trim().parse().ok()).unwrap_or(0)
    }

    /// Kills every process in `environment`'s cgroup.
    pub(crate) fn kill(&self, environment: &str) {
        _ = fs::write(self.cores.join(environment).join("cgroup.kill"), "1");
    }

    /// Kills what remains in `environment`'s cgroup and removes it.
    pub(crate) fn remove(&self, environment: &str) -> io::Result<()> {
        let cgroup = self.cores.join(environment);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            self.kill(environment);
            match fs::remove_dir(&cgroup) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                // Busy until its processes are reaped.
                Err(error) if Instant::now() < deadline && Errno::from_io_error(&error) == Some(Errno::BUSY) => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                result => return result,
            }
        }
    }
}

fn create(cgroup: &Path) -> io::Result<()> {
    match fs::create_dir(cgroup) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}
