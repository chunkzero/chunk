//! What a restore reads, and how it stops.

use super::*;
use std::sync::atomic::Ordering;

/// Commits `id` as revision `revision + 1`, setting profile `id`.
fn put(store: &mut SqliteStore, id: &str, revision: u64) {
    store.commit(commit(id, revision, vec![write(id, Some(json!({"coins": 1})))])).unwrap();
}

/// Storage whose ownership checks fail while set, so an upload is stored without being confirmed.
#[derive(Default)]
struct Unconfirmed {
    storage: Arc<Memory>,
    /// Fails the check after the next object stored.
    armed: std::sync::atomic::AtomicBool,
    failing: std::sync::atomic::AtomicBool,
}

impl ObjectStorage for Unconfirmed {
    fn put(&self, key: &str, bytes: Vec<u8>) -> io::Result<()> {
        self.failing.store(self.armed.swap(false, Ordering::SeqCst), Ordering::SeqCst);
        self.storage.put(key, bytes)
    }

    fn create(&self, key: &str, bytes: Vec<u8>) -> io::Result<bool> {
        self.storage.create(key, bytes)
    }

    fn get(&self, key: &str) -> io::Result<Vec<u8>> {
        self.storage.get(key)
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<Listed>> {
        if self.failing.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("unreachable"));
        }
        self.storage.list(prefix)
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.storage.delete(key)
    }
}

fn objects(storage: &Memory) -> Vec<segment::Object> {
    storage.keys().iter().filter_map(|key| segment::Object::parse(key, 0)).collect()
}

#[test]
fn opening_reads_only_the_objects_a_restore_needs() {
    let storage = Arc::new(Memory::default());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data.db");
    let (mut store, replicator) = open(&path, snapshotting(&storage));
    store.apply_schema(&schema()).unwrap();
    replicator.flush().unwrap();
    for revision in 1..12 {
        put(&mut store, &format!("c{revision}"), revision);
        replicator.flush().unwrap();
    }
    drop((store, replicator));
    let stored = count(&storage, "/segments/");
    let opening = Opening::default();
    let remote = Remote::load(storage.as_ref(), &opening).unwrap();
    let epoch = remote.latest_epoch().unwrap();
    let (segments, _) = remote.since_snapshot(epoch);
    assert!(stored > 6 && segments <= 2, "{segments} of {stored}");
    // Listing starts from the snapshot before the latest, two segments earlier.
    assert!(remote.uploaded(epoch) > remote.base(epoch).unwrap() || segments == 0);
    assert!(opening.steps() > 0);

    let restored = directory.path().join("restored.db");
    drop(open(&restored, manual(&storage)));
    assert_eq!(dump(&restored), dump(&path));
}

#[test]
fn a_repeated_upload_never_stores_a_segment_reaching_back_before_a_snapshot() {
    let storage = Arc::new(Unconfirmed::default());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data.db");
    let replication = Replication { snapshot_segments: 1, ..manual_on(storage.clone()) };
    let (mut store, replicator) = open(&path, replication);
    store.apply_schema(&schema()).unwrap();
    replicator.flush().unwrap();
    put(&mut store, "one", 1);
    replicator.flush().unwrap();
    put(&mut store, "two", 2);
    // This snapshot is stored, but the upload fails before it counts, and the next one starts with later commits.
    storage.armed.store(true, Ordering::SeqCst);
    assert!(replicator.flush().is_err());
    put(&mut store, "three", 3);
    replicator.flush().unwrap();
    drop((store, replicator));

    let objects = objects(&storage.storage);
    let bases: Vec<_> = objects
        .iter()
        .filter_map(
            |object| if let segment::Object::Snapshot { sequence, .. } = object { Some(*sequence) } else { None },
        )
        .collect();
    assert_eq!(bases.len(), 2);
    for object in &objects {
        if let segment::Object::Segment { first, last, .. } = object {
            assert!(!bases.iter().any(|base| first <= base && base < last), "{object:?} spans one of {bases:?}");
        }
    }
    let restored = directory.path().join("restored.db");
    drop(open(&restored, manual(&storage.storage)));
    assert_eq!(dump(&restored), dump(&path));
}

#[test]
fn a_segment_an_earlier_version_stored_across_a_snapshot_is_still_replayed() {
    let storage = Arc::new(Memory::default());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data.db");
    let (mut store, replicator) = open(&path, manual(&storage));
    store.apply_schema(&schema()).unwrap();
    replicator.flush().unwrap();
    put(&mut store, "one", 1);
    replicator.flush().unwrap();
    put(&mut store, "two", 2);
    drop((store, replicator));
    // The same log with a snapshot after `two`, from a copy of the storage.
    let snapshotted = storage.copy();
    let (store, replicator) = open(&path, Replication { snapshot_segments: 0, ..manual(&snapshotted) });
    replicator.flush().unwrap();
    drop((store, replicator));
    let (mut store, replicator) = open(&path, manual(&storage));
    replicator.flush().unwrap();
    put(&mut store, "three", 3);
    replicator.flush().unwrap();
    drop((store, replicator));

    let segments: Vec<_> = storage.keys().into_iter().filter(|key| key.contains("/segments/")).collect();
    let [_, two, three] = segments.as_slice() else { panic!("{segments:?}") };
    let (Some(segment::Object::Segment { epoch, first, .. }), Some(segment::Object::Segment { last, .. })) =
        (segment::Object::parse(two, 0), segment::Object::parse(three, 0))
    else {
        panic!("{segments:?}")
    };
    let entries: Vec<_> = [two, three]
        .into_iter()
        .flat_map(|key| segment::decode(epoch, &storage.get(key).unwrap()).unwrap())
        .map(|entry| entry.encode().unwrap())
        .collect();
    let spanning = segment::encode(epoch, entries.iter().map(Vec::as_slice)).unwrap();
    storage.put(&segment::segment_key(epoch, first, last), spanning).unwrap();
    for key in [two, three] {
        storage.delete(key).unwrap();
    }
    let snapshot = segment::snapshot_key(epoch, first);
    storage.put(&snapshot, snapshotted.get(&snapshot).unwrap()).unwrap();

    let restored = directory.path().join("restored.db");
    drop(open(&restored, manual(&storage)));
    assert_eq!(dump(&restored), dump(&path));
}

#[test]
fn a_cancelled_restore_leaves_nothing_behind_and_the_next_open_restores() {
    let storage = Arc::new(Memory::default());
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("data.db");
    let (mut store, replicator) = open(&path, manual(&storage));
    store.apply_schema(&schema()).unwrap();
    replicator.flush().unwrap();
    put(&mut store, "one", 1);
    replicator.flush().unwrap();
    drop((store, replicator));

    let restored = directory.path().join("restored.db");
    let replication = manual(&storage);
    let opening = replication.opening();
    opening.cancel();
    let error = SqliteStore::open_replicated(&restored, "local", replication.clone()).map(drop).unwrap_err();
    assert!(matches!(error, Error::Interrupted), "{error}");
    assert!(opening.interrupted());
    drop(open(&restored, manual(&storage)));
    assert_eq!(dump(&restored), dump(&path));

    // Cancelled once the database exists, opening it is no restore and finishes.
    let replication = manual(&storage);
    let opening = replication.opening();
    opening.cancel();
    drop(open(&restored, replication));
    assert!(!opening.interrupted());
}
