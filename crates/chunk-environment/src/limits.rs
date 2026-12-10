//! What one core may use of its machine: memory for the backend's budgets, disk for its state directory, and upload
//! bandwidth for its log.

use chunk_service::optional;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

const MIB: u64 = 1024 * 1024;

/// One core's limits. Unset ones leave the resource to the machine.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CoreLimits {
    /// The memory the backend's budgets share. The machine's or the process's cgroup's memory applies when lower.
    pub memory_mib: Option<u64>,
    /// The state directory's disk: a third for the database, which a snapshot upload copies once more, a quarter for
    /// releases, assets and control's files, and a sixteenth for log waiting for upload, within the database's third.
    pub disk_mib: Option<u64>,
    /// How fast the log uploads, beyond a one-second burst; flushes on suspend and shutdown aren't paced.
    pub upload_kib_per_second: Option<u64>,
}

impl CoreLimits {
    /// A core's limits under management, unless its environment sets others.
    pub const MANAGED: Self = Self { memory_mib: Some(256), disk_mib: Some(2048), upload_kib_per_second: Some(4096) };

    /// Reads `CHUNK_MEMORY_MIB`, `CHUNK_DISK_MIB` and `CHUNK_UPLOAD_KIB_PER_SECOND`, each defaulting to `defaults`.
    /// # Errors
    /// Reports invalid variables.
    pub fn from_env(defaults: Self) -> io::Result<Self> {
        let read = |name: &str, default: Option<u64>| -> io::Result<Option<u64>> {
            match optional::<u64>(name)? {
                Some(0) => Err(io::Error::other(format!("{name} must be at least 1"))),
                Some(value) => Ok(Some(value)),
                None => Ok(default),
            }
        };
        Ok(Self {
            memory_mib: read("CHUNK_MEMORY_MIB", defaults.memory_mib)?,
            disk_mib: read("CHUNK_DISK_MIB", defaults.disk_mib)?,
            upload_kib_per_second: read("CHUNK_UPLOAD_KIB_PER_SECOND", defaults.upload_kib_per_second)?,
        })
    }

    pub(crate) fn memory_bytes(self) -> Option<usize> {
        self.memory_mib.map(|mib| usize::try_from(mib.saturating_mul(MIB)).unwrap_or(usize::MAX))
    }

    pub(crate) fn database_bytes(self) -> Option<u64> {
        self.disk_bytes().map(|disk| disk / 3)
    }

    /// What releases, assets and control's files may take of the state directory.
    pub(crate) fn file_bytes(self) -> Option<u64> {
        self.disk_bytes().map(|disk| disk / 4)
    }

    /// `replication`, paced and with its lag bounded by these limits.
    pub(crate) fn replication(self, mut replication: chunk_store::Replication) -> chunk_store::Replication {
        if let Some(disk) = self.disk_bytes() {
            replication = replication.with_lag_limit(disk / 16);
        }
        if let Some(kib) = self.upload_kib_per_second {
            replication = replication.with_upload_rate(kib.saturating_mul(1024));
        }
        replication
    }

    fn disk_bytes(self) -> Option<u64> {
        self.disk_mib.map(|mib| mib.saturating_mul(MIB))
    }
}

/// What core's files may take of the state directory: everything in it but the backend's store, which the database's
/// own limit bounds.
#[derive(Clone, Debug)]
pub(crate) struct FileQuota {
    pub state: PathBuf,
    pub bytes: u64,
}

impl FileQuota {
    /// The bytes left beside the files in the state directory, not counting its `skipped` entries. Blocks while it
    /// walks the directory.
    pub(crate) fn left(&self, skipped: &[&str]) -> io::Result<u64> {
        let skipped: Vec<_> = ["backend"].iter().chain(skipped).map(|name| self.state.join(name)).collect();
        Ok(self.bytes.saturating_sub(files_size(&self.state, &skipped)?))
    }
}

/// The bytes of the files under `path`, leaving out `skipped`.
fn files_size(path: &Path, skipped: &[PathBuf]) -> io::Result<u64> {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let mut total = 0;
    for entry in entries {
        let entry = entry?.path();
        if skipped.contains(&entry) {
            continue;
        }
        let metadata = match fs::symlink_metadata(&entry) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        total += if metadata.is_dir() { files_size(&entry, &[])? } else { metadata.len() };
    }
    Ok(total)
}
