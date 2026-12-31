use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Write},
    path::Path,
};

use super::{
    ForkSource, Listed, ObjectStorage, Opening, SnapshotId,
    segment::{self, Object},
};
use crate::{
    Error, Result,
    sqlite::{bootstrap, log::Replica},
};

/// Restores that keep finding storage changed after their claim give up after this many attempts.
const RESTORE_ATTEMPTS: usize = 8;

/// Segments a restore downloads at once: at most this many, and about this many bytes, which it holds in memory.
const FETCHES: usize = 32;
const FETCH_BYTES: u64 = 8 * 1024 * 1024;

/// What a store opening needs to know of the objects in storage: every epoch claimed, and of the newest epoch with a
/// snapshot, its snapshots and the segments a restore replays.
pub(crate) struct Remote {
    objects: Vec<Object>,
}

impl Remote {
    pub fn load(storage: &dyn ObjectStorage, opening: &Opening) -> Result<Self> {
        let epochs: BTreeSet<u64> =
            storage.directories("epochs")?.iter().filter_map(|name| name.parse().ok()).collect();
        opening.step();
        let mut objects: Vec<_> = epochs.iter().map(|epoch| Object::Claim { epoch: *epoch }).collect();
        for epoch in epochs.into_iter().rev() {
            let snapshots = parse(&storage.list(&segment::snapshots_key(epoch))?);
            opening.step();
            let mut bases: Vec<_> = snapshots
                .iter()
                .filter_map(
                    |object| if let Object::Snapshot { sequence, .. } = object { Some(*sequence) } else { None },
                )
                .collect();
            if bases.is_empty() {
                continue;
            }
            bases.sort_unstable();
            // From the snapshot before the latest, as earlier versions stored segments reaching back before a snapshot
            // whose upload they had to repeat.
            let from = bases.iter().rev().nth(1).unwrap_or(&0);
            let after = format!("{}/{:020}", segment::segments_key(epoch), from + 1);
            objects.extend(snapshots);
            objects.extend(parse(&storage.list_after(&segment::segments_key(epoch), &after)?));
            opening.step();
            break;
        }
        Ok(Self { objects })
    }

    pub fn latest_epoch(&self) -> Option<u64> {
        self.objects.iter().map(Object::epoch).max()
    }

    /// The newest epoch with a snapshot and the last sequence stored for it: the
    /// history a restore continues.
    pub fn source(&self) -> Option<(u64, u64)> {
        let snapshots = self.objects.iter().filter(|object| matches!(object, Object::Snapshot { .. }));
        let epoch = snapshots.map(Object::epoch).max()?;
        Some((epoch, self.uploaded(epoch)))
    }

    /// `snapshot` alone, as a history without later segments, if it is stored.
    pub fn at(storage: &dyn ObjectStorage, snapshot: SnapshotId) -> Result<Option<Self>> {
        let object = Object::Snapshot { epoch: snapshot.epoch, sequence: snapshot.sequence };
        let stored = parse(&storage.list(&segment::snapshots_key(snapshot.epoch))?);
        Ok(stored.contains(&object).then(|| Self { objects: vec![object] }))
    }

    /// The latest snapshot sequence of `epoch`.
    pub fn base(&self, epoch: u64) -> Option<u64> {
        self.objects
            .iter()
            .filter_map(|object| match object {
                Object::Snapshot { epoch: owner, sequence } if *owner == epoch => Some(*sequence),
                _ => None,
            })
            .max()
    }

    /// The last sequence stored for `epoch`, or zero before its first snapshot.
    pub fn uploaded(&self, epoch: u64) -> u64 {
        self.base(epoch).map_or(0, |base| self.segments(epoch).map(|(_, last, _)| last).fold(base, u64::max))
    }

    /// Segments and their bytes stored after the latest snapshot of `epoch`.
    pub fn since_snapshot(&self, epoch: u64) -> (usize, u64) {
        let base = self.base(epoch).unwrap_or(0);
        self.segments(epoch)
            .filter(|(_, last, _)| *last > base)
            .fold((0, 0), |(count, bytes), (_, _, size)| (count + 1, bytes + size))
    }

    /// The segments that continue `epoch` after `base`, in order.
    fn after(&self, epoch: u64, base: u64) -> Result<Vec<Segment>> {
        let mut segments: Vec<_> = self.segments(epoch).collect();
        segments.sort_unstable();
        let mut reached = base;
        let mut following = Vec::new();
        for (first, last, size) in segments {
            if last <= reached {
                continue;
            }
            if first > reached + 1 {
                return Err(Error::Corrupt("replicated log has a gap"));
            }
            reached = last;
            following.push((first, last, size));
        }
        Ok(following)
    }

    fn segments(&self, epoch: u64) -> impl Iterator<Item = Segment> {
        self.objects.iter().filter_map(move |object| match object {
            Object::Segment { epoch: owner, first, last, size } if *owner == epoch => Some((*first, *last, *size)),
            _ => None,
        })
    }
}

/// A segment's first and last sequence and its bytes.
type Segment = (u64, u64, u64);

fn parse(listed: &[Listed]) -> Vec<Object> {
    listed.iter().filter_map(|listed| Object::parse(&listed.key, listed.size)).collect()
}

/// Builds `path` from the newest epoch's latest snapshot and its later segments,
/// or as an empty database when storage has no snapshot, under a newly claimed
/// epoch. Leaves `path` untouched when anything fails.
///
/// The claim is only kept if a listing after it shows the same history the
/// restore replayed and no newer claim; otherwise the restore starts over, so it
/// never continues from a history a writer extended or another restore replaced.
///
/// Fails with [`Error::Interrupted`] once `opening` is cancelled.
pub(crate) fn restore(path: &Path, environment: &str, storage: &dyn ObjectStorage, opening: &Opening) -> Result<()> {
    install(path, |temporary| {
        for _ in 0..RESTORE_ATTEMPTS {
            let remote = Remote::load(storage, opening)?;
            let _ = fs::remove_file(temporary);
            let replica = rebuild(temporary, environment, (storage, opening), &remote)?;
            let token = replica.token()?;
            let claimed = remote.latest_epoch().unwrap_or(0) + 1;
            if !storage.create(&segment::claim_key(claimed), token.clone().into_bytes())? {
                continue;
            }
            let current = Remote::load(storage, opening)?;
            if current.latest_epoch() == Some(claimed) && current.source() == remote.source() {
                return replica.finish(claimed, &token, environment);
            }
        }
        Err(Error::Replication("object storage kept changing during restore".into()))
    })
}

/// Restores `source` into `path` as `environment`, owning the epoch after every
/// one claimed in `target`, which must hold no snapshot yet. Only reads from the
/// source's storage. As in a restore, the claim is kept only if `target` shows
/// no snapshot and no newer claim after it; otherwise the fork fails with
/// [`Error::StaleReplica`].
pub(crate) fn fork(
    path: &Path,
    source: &ForkSource,
    environment: &str,
    target: &dyn ObjectStorage,
    keep_jobs: bool,
    opening: &Opening,
) -> Result<()> {
    let existing = Remote::load(target, opening)?;
    if existing.source().is_some() {
        return Err(Error::Invalid("fork target storage already holds a snapshot"));
    }
    let storage = source.replication.storage();
    let remote = match source.snapshot {
        Some(snapshot) => {
            Remote::at(storage, snapshot)?.ok_or(Error::Invalid("fork snapshot is not in the source storage"))?
        }
        None => Remote::load(storage, opening)?,
    };
    if remote.source().is_none() {
        return Err(Error::Invalid("fork source has no snapshot"));
    }
    install(path, |temporary| {
        let replica = rebuild(temporary, &source.environment, (storage, opening), &remote)?;
        // Cleaned before the file is installed, so no interruption leaves source work behind.
        replica.discard_inherited(keep_jobs)?;
        let token = replica.token()?;
        let claimed = existing.latest_epoch().unwrap_or(0) + 1;
        if !target.create(&segment::claim_key(claimed), token.clone().into_bytes())? {
            return Err(Error::StaleReplica);
        }
        let current = Remote::load(target, opening)?;
        if current.latest_epoch() != Some(claimed) || current.source().is_some() {
            return Err(Error::StaleReplica);
        }
        replica.finish(claimed, &token, environment)
    })
}

/// Writes the replayed history of `remote` into the new private file `temporary`.
fn rebuild(
    temporary: &Path,
    environment: &str,
    (storage, opening): (&dyn ObjectStorage, &Opening),
    remote: &Remote,
) -> Result<Replica> {
    let file = super::create_private(temporary)?;
    let Some((epoch, _)) = remote.source() else {
        // A new environment, or one whose database was lost before its first upload.
        drop(file);
        drop(bootstrap::open(temporary, environment)?);
        return Replica::open(temporary, environment, 1, 0);
    };
    let base = remote.base(epoch).unwrap_or(0);
    let mut download = Download { file, opening };
    storage
        .get_into(&segment::snapshot_key(epoch, base), &mut download)
        .map_err(|error| if opening.interrupted() { Error::Interrupted } else { error.into() })?;
    drop(download);
    let mut replica = Replica::open(temporary, environment, epoch, base)?;
    let following = remote.after(epoch, base)?;
    let mut waiting = following.as_slice();
    while !waiting.is_empty() {
        let mut bytes = 0;
        let fits = waiting.iter().take(FETCHES).take_while(|(_, _, size)| {
            bytes += size;
            bytes <= FETCH_BYTES
        });
        let (batch, rest) = waiting.split_at(fits.count().max(1));
        waiting = rest;
        for downloaded in fetch(storage, opening, epoch, batch) {
            let entries = segment::decode(epoch, &downloaded?)?;
            let applied = replica.sequence();
            for entry in entries.iter().filter(|entry| entry.sequence > applied) {
                replica.replay(entry)?;
            }
        }
    }
    Ok(replica)
}

/// Downloads `segments` at once, as each takes a round trip however small it is.
fn fetch(storage: &dyn ObjectStorage, opening: &Opening, epoch: u64, segments: &[Segment]) -> Vec<Result<Vec<u8>>> {
    std::thread::scope(|scope| {
        let downloads: Vec<_> = segments
            .iter()
            .map(|(first, last, _)| {
                scope.spawn(move || {
                    let bytes = storage.get(&segment::segment_key(epoch, *first, *last))?;
                    opening.restoring()?;
                    Ok(bytes)
                })
            })
            .collect();
        downloads
            .into_iter()
            .map(|download| download.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)))
            .collect()
    })
}

/// A snapshot being written, which follows and stops with the restore it belongs to.
struct Download<'a> {
    file: File,
    opening: &'a Opening,
}

impl Write for Download<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.opening.restoring().map_err(io::Error::other)?;
        self.file.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Replaces `path` with the file `build` writes beside it, keeping `path`'s permissions.
fn install(path: &Path, build: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let temporary = super::sibling(path, "restore");
    let result = (|| {
        build(&temporary)?;
        fs::set_permissions(&temporary, fs::metadata(path)?.permissions())?;
        File::open(&temporary)?.sync_all()?;
        fs::rename(&temporary, path)?;
        if let Some(directory) = path.parent() {
            File::open(directory)?.sync_all()?;
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}
