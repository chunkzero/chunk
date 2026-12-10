use std::{
    ffi::{OsStr, OsString},
    io,
    os::unix::process::CommandExt,
    path::Path,
};

/// Runs a core from `chunk-cell exec <cgroup> <uid> <program>`: joins `<cgroup>` before the core allocates anything,
/// then replaces itself with `<program>` under `<uid>` and its group of the same number. An empty `<cgroup>` or `<uid>`
/// leaves that unchanged. Returns only on failure.
#[must_use]
pub fn exec(arguments: &[OsString]) -> io::Error {
    let [cgroup, uid, program] = arguments else {
        return io::Error::other("usage: chunk-cell exec <cgroup> <uid> <program>");
    };
    if !cgroup.is_empty()
        && let Err(error) = std::fs::write(Path::new(cgroup).join("cgroup.procs"), "0")
    {
        return error;
    }
    let mut command = std::process::Command::new(program);
    if !uid.is_empty() {
        let Some(uid) = OsStr::to_str(uid).and_then(|uid| uid.parse().ok()) else {
            return io::Error::other("invalid uid");
        };
        command.uid(uid).gid(uid);
    }
    command.exec()
}
