//! What a core and the whole machine use, read from `/proc` and the state directory.

use chunk_management::v1::MachineUsage;
use std::{fs, os::unix::fs::MetadataExt, path::Path};

/// Resident memory of process `pid`.
pub(crate) fn resident_bytes(pid: u32) -> Option<u64> {
    let statm = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * rustix::param::page_size() as u64)
}

/// User and system CPU time of process `pid`.
pub(crate) fn cpu_micros(pid: u32) -> Option<u64> {
    let fields = stat(pid)?;
    // utime and stime, the 14th and 15th fields.
    let ticks: u64 = fields.get(11)?.parse::<u64>().ok()? + fields.get(12)?.parse::<u64>().ok()?;
    Some(ticks * 1_000_000 / rustix::param::clock_ticks_per_second())
}

/// When process `pid` started, in clock ticks since boot, unless it exited: with its ID, it names one process.
pub(crate) fn start_time(pid: u32) -> Option<u64> {
    let fields = stat(pid)?;
    if matches!(fields.first()?.as_str(), "Z" | "X") {
        return None;
    }
    // starttime, the 22nd field.
    fields.get(19)?.parse().ok()
}

/// The fields of `/proc/<pid>/stat` after the command name, starting with the state.
fn stat(pid: u32) -> Option<Vec<String>> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    Some(rest.split_whitespace().map(str::to_owned).collect())
}

/// The space `directory`'s files take on disk, without following links.
pub(crate) fn disk_bytes(directory: &Path) -> u64 {
    let mut total = 0;
    let mut pending = vec![directory.to_owned()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else { continue };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else { continue };
            total += metadata.blocks() * 512;
            if metadata.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    total
}

/// The log bytes waiting for upload, as core last published them in its directory.
pub(crate) fn upload_lag(directory: &Path) -> Option<u64> {
    let stats: serde_json::Value = serde_json::from_slice(&fs::read(directory.join("stats.json")).ok()?).ok()?;
    stats.get("upload_lag_bytes")?.as_u64()
}

/// What the whole machine uses, with the disk that holds `state`.
pub(crate) fn machine(state: &Path) -> Option<MachineUsage> {
    let (cpus, cpu_busy_micros) = machine_cpu(&fs::read_to_string("/proc/stat").ok()?)?;
    let memory = fs::read_to_string("/proc/meminfo").ok()?;
    let disk = rustix::fs::statvfs(state).ok()?;
    Some(MachineUsage {
        cpus,
        cpu_busy_micros,
        memory_total_bytes: meminfo(&memory, "MemTotal:")?,
        memory_available_bytes: meminfo(&memory, "MemAvailable:")?,
        disk_total_bytes: disk.f_blocks * disk.f_frsize,
        disk_available_bytes: disk.f_bavail * disk.f_frsize,
    })
}

/// How many CPUs `/proc/stat` lists, and the time they weren't idle.
fn machine_cpu(stat: &str) -> Option<(u32, u64)> {
    let mut lines = stat.lines();
    let ticks: Vec<u64> =
        lines.next()?.strip_prefix("cpu ")?.split_whitespace().map(str::parse).collect::<Result<_, _>>().ok()?;
    // user, nice, system, irq, softirq and steal. The guest times after them are part of user and nice.
    let busy: u64 = [0, 1, 2, 5, 6, 7].iter().filter_map(|&field| ticks.get(field)).sum();
    let cpus = lines.take_while(|line| line.starts_with("cpu")).count();
    Some((u32::try_from(cpus).ok()?, busy * 1_000_000 / rustix::param::clock_ticks_per_second()))
}

/// The bytes `/proc/meminfo` gives for `name`.
fn meminfo(memory: &str, name: &str) -> Option<u64> {
    let line = memory.lines().find_map(|line| line.strip_prefix(name))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib * 1024)
}

#[cfg(test)]
mod tests {
    #[test]
    fn busy_cpu_time_leaves_out_idle_waiting_and_guest_time() {
        let stat =
            "cpu  100 10 50 900 40 5 5 30 20 2\ncpu0 50 5 25 450 20 0 0 0 0 0\ncpu1 50 5 25 450 20 0 0 0 0 0\nintr 1\n";
        let ticks = 200 * 1_000_000 / rustix::param::clock_ticks_per_second();
        assert_eq!(super::machine_cpu(stat), Some((2, ticks)));
    }
}
