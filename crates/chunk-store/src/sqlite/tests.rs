use super::*;
use crate::{
    DocumentKey, IndexRange,
    tests::{commit, operation, write},
};
use serde_json::json;

mod jobs;
mod migrations;
mod queries;
mod retention;
mod schemas;
mod transactions;
mod wal;

fn open() -> (tempfile::TempDir, SqliteStore) {
    let directory = tempfile::tempdir().unwrap();
    let mut store = SqliteStore::open(directory.path().join("data.db"), "local").unwrap();
    store.apply_schema(&crate::tests::schema()).unwrap();
    (directory, store)
}

fn totals(store: &SqliteStore) -> (usize, usize) {
    store
        .connection
        .query_row("SELECT document_count, document_bytes FROM _chunk_metadata", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap()
}

fn by_coins() -> IndexRange {
    IndexRange {
        index: crate::tests::index("profiles", "by_coins", &["coins"]),
        prefix: vec![],
        start: None,
        end: None,
        limit: 100,
    }
}

#[test]
fn commits_past_the_size_limit_are_rejected_while_the_store_stays_usable() {
    let (_directory, mut store) = open();
    let notes = serde_json::from_value(json!({"notes": {"fields": {"text": {"schema": {"type": "string"}}}}})).unwrap();
    store.apply_schema(&notes).unwrap();
    let pragma = |store: &SqliteStore, name| -> u64 {
        store.connection.pragma_query_value(None, name, |row| row.get(0)).unwrap()
    };
    let page = pragma(&store, "page_size");
    let note =
        |id: &str, kib: usize| crate::tests::write_to("notes", id, Some(json!({"text": "x".repeat(kib * 1024)})));
    store.set_max_bytes((pragma(&store, "page_count") + 64) * page).unwrap();
    let mut revision = store.snapshot().unwrap().revision.0;
    let mut written = 0;
    let error = loop {
        let id = format!("n{written}");
        match store.commit(commit(&id, revision, vec![note(&id, 8)])) {
            Ok(outcome) => (revision, written) = (outcome.revision.0, written + 1),
            Err(error) => break error,
        }
        assert!(written < 100, "the size limit never applied");
    };
    assert!(matches!(error, Error::Capacity) && written > 0, "{error}");
    assert!(pragma(&store, "page_count") <= pragma(&store, "max_page_count"));

    // Sharing a durable write, only the commit without room is rejected.
    store.set_max_bytes((pragma(&store, "page_count") + 64) * page).unwrap();
    let fits = commit("fits", revision, vec![write("a", Some(json!({"coins": 1})))]);
    let large = commit("large", revision + 1, vec![note("large", 128)]);
    let results = store.batch(vec![crate::tests::request(fits, vec![]), crate::tests::request(large, vec![])]);
    assert_eq!(crate::tests::committed(&results[0]), Revision(revision + 1));
    assert!(matches!(results[1], Err(Error::Capacity)), "{:?}", results[1]);
    assert!(store.snapshot().unwrap().get(&DocumentKey::new("notes", "large").unwrap()).unwrap().is_none());

    // Past the limit itself, the whole write is rolled back and every request in it rejected.
    store.max_pages = None;
    let results = store.batch(vec![
        crate::tests::request(commit("small", revision + 1, vec![write("b", Some(json!({"coins": 1})))]), vec![]),
        crate::tests::request(commit("huge", revision + 2, vec![note("huge", 512)]), vec![]),
    ]);
    assert!(results.iter().all(|result| matches!(result, Err(Error::Capacity))), "{results:?}");
    assert_eq!(store.snapshot().unwrap().revision, Revision(revision + 1));
}

#[test]
fn the_reserve_refuses_no_op_mutations_and_retry_contexts_but_not_system_commits() {
    let (_directory, mut store) = open();
    let schema = json!({
        "notes": {"fields": {"text": {"schema": {"type": "string"}}}},
        "chunk_hosts": {"fields": {"name": {"schema": {"type": "string"}}}},
    });
    store.apply_schema(&serde_json::from_value(schema).unwrap()).unwrap();
    let mut revision = store.snapshot().unwrap().revision.0;
    for index in 0..16 {
        let id = format!("n{index}");
        let note = crate::tests::write_to("notes", &id, Some(json!({"text": "x".repeat(64 * 1024)})));
        revision = store.commit(commit(&id, revision, vec![note])).unwrap().revision.0;
    }
    // Small writes fit the database, but only within its reserve.
    let pragma = |name| -> u64 { store.connection.pragma_query_value(None, name, |row| row.get(0)).unwrap() };
    let (pages, page) = (pragma("page_count"), pragma("page_size"));
    assert!((pages + 16) / 16 > 8, "{pages} pages");
    store.set_max_bytes((pages + 16) * page).unwrap();

    let no_op = store.commit(commit("no-op", revision, vec![]));
    assert!(matches!(no_op, Err(Error::Capacity)), "{no_op:?}");
    let context = RetryContext { deployment: "v1".into(), timestamp: 1, seed: 2 };
    let prepared = store.prepare_operation(&operation("retry"), context);
    assert!(matches!(prepared, Err(Error::Capacity)), "{prepared:?}");

    let host = crate::tests::write_to("chunk_hosts", "h", Some(json!({"name": "h"})));
    let system = Request::Commit { commit: commit("chunk/1/1", revision, vec![host]), intents: vec![], system: true };
    let results = store.batch(vec![system]);
    assert_eq!(crate::tests::committed(&results[0]), Revision(revision + 1));
}

#[test]
fn storage_contract() {
    let (_directory, mut store) = open();
    crate::tests::snapshots_preserve_point_and_empty_range_reads_across_atomic_changes(&mut store);
}

#[test]
fn a_failure_after_document_writes_rolls_back_documents_indexes_counters_and_outcome() {
    let (_directory, mut store) = open();
    let schema = [("stats".into(), crate::tests::schema()["profiles"].clone())].into();
    store.apply_schema(&schema).unwrap();
    let stats = crate::tests::write_to("stats", "a", Some(json!({"coins": 2})));
    let context = RetryContext { deployment: "v1".into(), timestamp: 123, seed: 42 };
    store.prepare_operation(&operation("failed"), context.clone()).unwrap();
    store.connection.execute_batch("CREATE TRIGGER fail_outcome BEFORE INSERT ON _chunk_operations BEGIN SELECT RAISE(ABORT, 'injected failure'); END;").unwrap();
    assert!(store.commit(commit("failed", 2, vec![write("a", Some(json!({"coins": 1}))), stats.clone()])).is_err());
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.revision, Revision(2));
    assert!(snapshot.scan_index(&by_coins()).unwrap().is_empty());
    assert!(snapshot.get(&DocumentKey::new("profiles", "a").unwrap()).unwrap().is_none());
    assert_eq!(totals(&store), (0, 0));
    assert!(snapshot.get(&stats.key).unwrap().is_none());
    assert!(
        snapshot
            .scan_index(&IndexRange { index: crate::tests::index("stats", "by_coins", &["coins"]), ..by_coins() })
            .unwrap()
            .is_empty()
    );
    assert!(store.outcome(&operation("failed")).unwrap().is_none());
    assert_eq!(
        store.prepare_operation(&operation("failed"), RetryContext { seed: 99, ..context.clone() }).unwrap(),
        context
    );
    store.connection.execute_batch("DROP TRIGGER fail_outcome;").unwrap();
    assert_eq!(
        store.commit(commit("failed", 2, vec![write("a", Some(json!({"coins": 1}))), stats])).unwrap().revision,
        Revision(3)
    );
    assert_eq!(totals(&store), (2, 22));
    assert!(
        !store
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM _chunk_retry_contexts WHERE operation_id = ?1)",
                ["failed"],
                |row| row.get::<_, bool>(0),
            )
            .unwrap()
    );
}

#[test]
fn restart_recovers_unknown_outcomes_and_excludes_another_environment_writer() {
    let (directory, mut store) = open();
    let path = directory.path().join("data.db");
    assert!(matches!(SqliteStore::open(&path, "local"), Err(Error::WriterLocked)));
    let outcome = store.commit(commit("lost-reply", 1, vec![write("player", Some(json!({"coins": 4})))])).unwrap();
    drop(store);
    assert!(matches!(SqliteStore::open(&path, "other"), Err(Error::EnvironmentMismatch)));
    let mut store = SqliteStore::open(&path, "local").unwrap();
    assert_eq!(store.outcome(&operation("lost-reply")).unwrap(), Some(outcome.clone()));
    assert_eq!(store.commit(commit("lost-reply", 0, vec![])).unwrap(), outcome);
    assert_eq!(store.snapshot().unwrap().revision, Revision(2));
    assert_eq!(store.snapshot().unwrap().scan_index(&by_coins()).unwrap()[0].0, "player");
    let mismatched = Operation { fingerprint: [8; 32], ..operation("lost-reply") };
    assert!(matches!(store.outcome(&mismatched), Err(Error::OperationMismatch)));
    assert_eq!(store.commit(commit("next", 2, vec![])).unwrap().revision, Revision(3));
}

#[test]
fn committed_wal_survives_exit_without_destructors() {
    const CHILD_PATH: &str = "CHUNK_STORE_CRASH_TEST_PATH";
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let mut store = SqliteStore::open(path, "local").unwrap();
        store.apply_schema(&crate::tests::schema()).unwrap();
        store.commit(commit("crash-reply", 1, vec![write("player", Some(json!({"coins": 9})))])).unwrap();
        // Exit skips connection close/checkpoint and simulates a lost commit reply.
        std::process::exit(0);
    }
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("crash.db");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sqlite::tests::committed_wal_survives_exit_without_destructors"])
        .env(CHILD_PATH, &path)
        .status()
        .unwrap();
    assert!(status.success());
    let mut store = SqliteStore::open(path, "local").unwrap();
    let recovered = store.outcome(&operation("crash-reply")).unwrap().unwrap();
    assert_eq!(recovered.revision, Revision(2));
    assert_eq!(store.commit(commit("crash-reply", 0, vec![])).unwrap(), recovered);
    assert_eq!(
        store.snapshot().unwrap().get(&DocumentKey::new("profiles", "player").unwrap()).unwrap().unwrap().value,
        json!({"coins": 9})
    );
    assert_eq!(totals(&store), (1, 11));
}

#[test]
fn capacity_totals_follow_replacements_and_deletes() {
    let (_directory, mut store) = open();
    store
        .commit(commit("one", 1, vec![write("a", Some(json!({"coins": 1}))), write("b", Some(json!({"coins": 20})))]))
        .unwrap();
    assert_eq!(totals(&store), (2, 23));
    store
        .commit(commit(
            "two",
            2,
            vec![write("a", Some(json!({"coins": 100}))), write("b", None), write("missing", None)],
        ))
        .unwrap();
    assert_eq!(totals(&store), (1, 13));
    let full = write::MAX_DOCUMENT_TOTAL_BYTES - 13;
    store.connection.execute("UPDATE _chunk_metadata SET document_bytes = document_bytes + ?1", [full]).unwrap();
    assert!(matches!(
        store.commit(commit("too-large", 3, vec![write("b", Some(json!({"coins": 1})))])),
        Err(Error::Capacity)
    ));
    assert_eq!(totals(&store), (1, 13 + full));
    assert_eq!(store.snapshot().unwrap().revision, Revision(3));
    assert!(store.outcome(&operation("too-large")).unwrap().is_none());
}

#[test]
fn reused_read_connections_stay_pinned_while_held_and_see_later_commits() {
    let (_directory, mut store) = open();
    let key = DocumentKey::new("profiles", "alice").unwrap();
    let coins = |snapshot: &Snapshot| snapshot.get(&key).unwrap().map(|document| document.value["coins"].clone());
    drop(store.snapshot().unwrap());
    assert_eq!(store.readers.idle(), 1);

    store.commit(commit("one", 1, vec![write("alice", Some(json!({"coins": 1})))])).unwrap();
    let held = store.snapshot().unwrap();
    assert_eq!(store.readers.idle(), 0);
    store.commit(commit("two", 2, vec![write("alice", Some(json!({"coins": 2})))])).unwrap();
    let latest = store.snapshot().unwrap();
    assert_eq!((held.revision, coins(&held)), (Revision(2), Some(json!(1))));
    assert_eq!((latest.revision, coins(&latest)), (Revision(3), Some(json!(2))));

    drop(held);
    assert_eq!(store.readers.idle(), 1);
    let reused = store.snapshot().unwrap();
    assert_eq!((reused.revision, coins(&reused)), (Revision(3), Some(json!(2))));
}
