//! Starting one core's process and signalling it.

use chunk_management::v1::CellCore;
use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    process::Stdio,
};

/// Variables the agent sets itself, which a core's `env` can't replace.
const RESERVED: [&str; 14] = [
    "CHUNK_ENVIRONMENT_ID",
    "CHUNK_ENVIRONMENT_TOKEN",
    "CHUNK_MANAGEMENT_URL",
    "CHUNK_STATE",
    "CHUNK_CORE_BIND",
    "CHUNK_CONTROL_BIND",
    "CHUNK_PRIVATE_ADDRESS",
    "CHUNK_MEMORY_MIB",
    "CHUNK_DISK_MIB",
    "CHUNK_UPLOAD_KIB_PER_SECOND",
    "CHUNK_FUNCTION_RUNNER",
    "CHUNK_FUNCTION_RUNNER_CREDENTIAL",
    "TOKIO_WORKER_THREADS",
    "PATH",
];

/// What every core of the cell shares.
pub(crate) struct Programs {
    pub(crate) core: PathBuf,
    pub(crate) exec: PathBuf,
    pub(crate) management_url: String,
    pub(crate) private_address: IpAddr,
    pub(crate) workers: u32,
}

/// A started core, signalled through its pidfd so a signal never reaches a process that reused its ID.
pub(crate) struct Process {
    pub(crate) pid: u32,
    pidfd: OwnedFd,
}

impl Process {
    pub(crate) fn signal(&self, signal: Signal) {
        _ = pidfd_send_signal(&self.pidfd, signal);
    }
}

/// Starts `core` with its state in `directory`, in `cgroup` and as `uid` when given. Its process ends when the
/// returned child is dropped.
pub(crate) fn spawn(
    programs: &Programs,
    core: &CellCore,
    directory: &Path,
    cgroup: Option<&Path>,
    uid: Option<u32>,
) -> io::Result<(Process, tokio::process::Child)> {
    let mut command = tokio::process::Command::new(&programs.exec);
    command
        .arg("exec")
        .arg(cgroup.unwrap_or(Path::new("")))
        .arg(uid.map(|uid| uid.to_string()).unwrap_or_default())
        .arg(&programs.core)
        .env_clear()
        .envs(env(programs, core, directory))
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let child = command.spawn()?;
    let pid = child.id().ok_or_else(|| io::Error::other("the core exited at once"))?;
    let raw = Pid::from_raw(i32::try_from(pid).map_err(io::Error::other)?).ok_or_else(|| io::Error::other("pid 0"))?;
    // The child isn't reaped before it is waited for, so its ID still names it here.
    let pidfd = pidfd_open(raw, PidfdFlags::empty())?;
    Ok((Process { pid, pidfd }, child))
}

fn env(programs: &Programs, core: &CellCore, directory: &Path) -> Vec<(String, String)> {
    let slot = core.slot.unwrap_or_default();
    let limits = core.limits.unwrap_or_default();
    // A loopback private address would collide with the control listener, which then takes any free port.
    let control_port = if programs.private_address.is_loopback() { 0 } else { slot.port };
    let mut env: Vec<(String, String)> = core
        .env
        .iter()
        .filter(|(name, _)| !RESERVED.contains(&name.as_str()))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut set = |name: &str, value: String| env.push((name.to_owned(), value));
    set("PATH", "/usr/local/bin:/usr/bin:/bin".into());
    set("CHUNK_ENVIRONMENT_ID", core.environment_id.clone());
    set("CHUNK_ENVIRONMENT_TOKEN", core.environment_token.clone());
    set("CHUNK_MANAGEMENT_URL", programs.management_url.clone());
    set("CHUNK_STATE", directory.display().to_string());
    set("CHUNK_CORE_BIND", SocketAddr::new(programs.private_address, port(slot.port)).to_string());
    set("CHUNK_CONTROL_BIND", SocketAddr::from(([127, 0, 0, 1], port(control_port))).to_string());
    set("CHUNK_PRIVATE_ADDRESS", programs.private_address.to_string());
    set("TOKIO_WORKER_THREADS", programs.workers.to_string());
    // glibc raises this threshold when a large buffer is freed, and then keeps such buffers in the arena of each thread
    // that read a release. Fixed at its default, they go back to the system.
    set("MALLOC_MMAP_THRESHOLD_", "131072".into());
    for (name, value) in [
        ("CHUNK_MEMORY_MIB", limits.memory_mib),
        ("CHUNK_DISK_MIB", limits.disk_mib),
        ("CHUNK_UPLOAD_KIB_PER_SECOND", limits.upload_kib_per_second),
    ] {
        if value > 0 {
            set(name, value.to_string());
        }
    }
    if !core.function_runner.is_empty() {
        set("CHUNK_FUNCTION_RUNNER", core.function_runner.clone());
        set("CHUNK_FUNCTION_RUNNER_CREDENTIAL", core.function_runner_credential.clone());
    }
    env
}

/// Slot ports are validated to fit.
fn port(port: u32) -> u16 {
    u16::try_from(port).unwrap_or(0)
}
