use super::*;

fn open() -> (tempfile::TempDir, Authority) {
    let directory = tempfile::tempdir().unwrap();
    let store = chunk_store::SqliteStore::open(directory.path().join("control.sqlite"), "test").unwrap();
    let backend = chunk_backend::Backend::new("test".into(), Box::new(store)).unwrap();
    let config = Config { environment: "test".into(), defers_retirement: false };
    (directory, Authority::open(backend.system(), &config, false).unwrap())
}

#[test]
fn a_leader_that_recovered_before_another_commit_ended_cuts_from_a_resolved_tip() {
    let (_directory, authority) = open();
    let first = {
        let mut store = authority.lock().unwrap();
        authority
            .apply(&mut store, |state| {
                state.method_sequence = Generation::PENDING.wire();
                Ok(())
            })
            .unwrap();
        authority.cut(&mut store).unwrap().unwrap()
    };
    let mut store = authority.lock().unwrap();
    authority
        .apply(&mut store, |state| {
            state.stopping.insert("a".into());
            Ok(())
        })
        .unwrap();
    // The second leader recovers while the first group commits, which then ends before it selects its group.
    *authority.cutting.lock().unwrap() = Some(Box::new(move |authority| authority.commit(first).unwrap()));
    let second = authority.cut(&mut store).unwrap().unwrap();
    authority.commit(second).unwrap();
    drop(store);
    let state = authority.read().unwrap();
    assert!(state.stopping.contains("a"));
    // The first group's row names its commit, not the placeholder it had while committing.
    assert_ne!(state.method_sequence, Generation::committing(1).wire());
    assert_ne!(state.method_sequence, Generation::PENDING.wire());
    assert_eq!(state.method_sequence, authority.tip().method_sequence);
}
