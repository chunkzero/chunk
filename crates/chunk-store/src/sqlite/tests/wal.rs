use super::*;

/// Commits `id` with 256 KiB of text.
fn note(store: &mut SqliteStore, revision: Revision, id: &str) -> Snapshot {
    let write = crate::tests::write_to("notes", "note", Some(json!({"text": id.repeat(64 * 1024)})));
    store.commit(commit(id, revision.0, vec![write])).unwrap();
    store.snapshot().unwrap()
}

fn text(snapshot: &Snapshot) -> String {
    let note = snapshot.get(&DocumentKey::new("notes", "note").unwrap()).unwrap().unwrap();
    note.value["text"].as_str().unwrap()[..4].to_owned()
}

#[test]
fn the_write_ahead_log_stays_bounded_while_a_snapshot_is_always_held_and_older_ones_keep_their_state() {
    let (_directory, mut store) = open();
    let notes = serde_json::from_value(json!({"notes": {"fields": {"text": {"schema": {"type": "string"}}}}})).unwrap();
    let revision = store.apply_schema(&notes).unwrap();
    let wal = store.wal.clone();
    let size = || std::fs::metadata(&wal).unwrap().len();

    // As the backend does: each commit's snapshot replaces the one before it.
    let mut held = note(&mut store, revision, "0000");
    let mut largest = 0;
    for index in 1..200 {
        let id = format!("{index:04}");
        held = note(&mut store, held.revision, &id);
        assert_eq!(text(&held), id);
        largest = largest.max(size());
    }
    assert!(largest < 2 * WAL_BYTES, "{largest}");

    // A snapshot of an earlier state holds the log back rather than move on from what it reads.
    let old = held.clone();
    for index in 200..300 {
        held = note(&mut store, held.revision, &format!("{index:04}"));
    }
    assert!(size() > 2 * WAL_BYTES);
    assert_eq!(text(&old), "0199");
    drop(old);
    held = note(&mut store, held.revision, "0300");
    assert!(size() < WAL_BYTES);
    assert_eq!(text(&held), "0300");
}
