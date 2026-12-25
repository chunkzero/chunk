use std::{
    collections::VecDeque,
    future::{Future, poll_fn},
    pin::Pin,
    sync::mpsc,
    task::Poll,
};

use crate::engine::{DeploymentId, Limits};
use chunk_store::{
    Commit, DatabaseSchema, DocumentKey, Operation, Outcome, Reply, Request, Revision, Snapshot, SqliteStore, Storage,
};
use serde_json::{Value, json};
use tokio::sync::mpsc as signals;

use crate::{Backend, Call, Error, Limit, Update};
use integration::deployment;

pub(crate) const SOURCE: &str = r"
export function get(ctx, args) { return ctx.db.get('profiles', args.id)?.coins ?? 0; }
export function bump(ctx, args) {
  const value = (ctx.db.get('profiles', args.id)?.coins ?? 0) + 1;
  ctx.db.put('profiles', args.id, {coins: value});
  return ctx.db.get('profiles', args.id).coins;
}
export function put(ctx, args) { ctx.db.put('profiles', args.id, args.value); return null; }
export function remove(ctx, args) { ctx.db.delete('profiles', args.id); return null; }
export function scan(ctx) { return ctx.db.scan('profiles', 'x', 'z'); }
export function selected(ctx) {
  const id = ctx.db.get('profiles', 'selector').selected;
  return ctx.db.get('profiles', id).coins;
}
export function indexed(ctx) { return ctx.db.scanIndex({table:'profiles',index:'by_coins',prefix:[],start:1,end:4,limit:1}); }
export function seedIndex(ctx) {
  for(const [id,coins] of [['a',1],['b',2],['c',3]]) ctx.db.put('profiles',id,{coins});
  return null;
}
export function shiftIndex(ctx) {
  ctx.db.delete('profiles','a'); ctx.db.put('profiles','b',{coins:4});
  return indexed(ctx);
}
";

/// `source`, JavaScript whose exports take the raw context of their kind and their arguments, as a module. Each
/// source compiles once per test process, and once per toolchain cache.
pub(crate) fn module(source: &str) -> Vec<u8> {
    static MODULES: std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<std::sync::OnceLock<Vec<u8>>>>> =
        std::sync::Mutex::new(std::collections::BTreeMap::new());
    let module = MODULES.lock().unwrap().entry(source.to_owned()).or_default().clone();
    // Compiling blocks on a runtime of its own, so it runs off the test's.
    module
        .get_or_init(|| {
            std::thread::scope(|scope| scope.spawn(|| chunk_build::compile_script(source).unwrap()).join().unwrap())
        })
        .clone()
}

fn id() -> DeploymentId {
    DeploymentId::new("build").unwrap()
}
pub(crate) fn call(function: &str, arguments: Value) -> Call {
    Call {
        deployment: id(),
        function: function.into(),
        arguments: arguments.into(),
        caller: json!({"player": "alex"}).into(),
    }
}
fn value(update: &Update) -> Value {
    serde_json::from_str(&update.json).unwrap()
}

pub(crate) fn open(directory: &tempfile::TempDir) -> SqliteStore {
    let mut store = SqliteStore::open(directory.path().join("data.db"), "test").unwrap();
    store.apply_schema(&schema()).unwrap();
    store
}

/// The `profiles` table [`SOURCE`] reads and writes.
pub(crate) fn schema() -> DatabaseSchema {
    serde_json::from_value(json!({"profiles": {"fields": {
        "coins": {"schema": {"type": "integer"}, "optional": true},
        "selected": {"schema": {"type": "string"}, "optional": true}
    }, "indexes": {"by_coins": ["coins"]}}}))
    .unwrap()
}

/// Waits until `count` mutations are staged, the last of them `mutation`, which must not end first.
async fn staged(backend: &Backend, count: usize, mutation: Pin<&mut impl Future<Output = crate::Result<Update>>>) {
    tokio::select! {
        result = mutation => panic!("the mutation ended before it was staged: {:?}", result.map(|update| update.revision)),
        () = backend.staged(count) => {}
    }
}

pub(crate) async fn pending<F: Future>(mut future: Pin<&mut F>) {
    poll_fn(|cx| {
        assert!(matches!(future.as_mut().poll(cx), Poll::Pending), "response escaped before durability");
        Poll::Ready(())
    })
    .await;
}

#[derive(Debug, PartialEq)]
pub(crate) enum Notice {
    Preparing,
    Commit(usize),
    Scheduling,
    /// The requests of one shared durable write, as `prepare {id}` or `commit {id}`.
    Batch(Vec<String>),
}

pub(crate) struct ControlledStore {
    inner: SqliteStore,
    prepares: VecDeque<mpsc::Receiver<()>>,
    pub commits: Vec<mpsc::Receiver<()>>,
    committed: usize,
    notices: signals::UnboundedSender<Notice>,
    ambiguous: bool,
    snapshot_failure_after_commit: Option<std::io::Error>,
    snapshot_failure: Option<std::io::Error>,
    rejected: bool,
    attempts: Option<std::sync::Arc<std::sync::Mutex<Vec<Value>>>>,
    /// Holds the first scheduling command, keeping the commit thread busy.
    scheduling: Option<mpsc::Receiver<()>>,
    /// Sends shared writes to the inner store whole, reporting each one, rejecting the commit of operation `rejected`
    /// as invalid and refusing that of operation `full` for capacity.
    batched: bool,
    /// Holds the first shared write that contains a commit.
    batch: Option<mpsc::Receiver<()>>,
    /// Holds the first item of pending work; it fails once the sender drops.
    work: Option<mpsc::Receiver<()>>,
    /// Until set, pending work after its first run does nothing, leaving the commit thread free for writes.
    pause: Option<(std::sync::Arc<std::sync::atomic::AtomicBool>, usize)>,
    /// The most successful commits one underlying write has persisted.
    largest_write: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl ControlledStore {
    pub fn new(inner: SqliteStore, notices: signals::UnboundedSender<Notice>) -> Self {
        Self {
            inner,
            prepares: VecDeque::new(),
            commits: Vec::new(),
            committed: 0,
            notices,
            ambiguous: false,
            snapshot_failure_after_commit: None,
            snapshot_failure: None,
            rejected: false,
            attempts: None,
            scheduling: None,
            batched: false,
            batch: None,
            work: None,
            pause: None,
            largest_write: std::sync::Arc::default(),
        }
    }

    /// The outcome of work held back by `pause` or the `work` gate, if it is.
    fn stalled(&mut self) -> Option<chunk_store::Result<()>> {
        if let Some((open, runs)) = &mut self.pause {
            if *runs > 0 && !open.load(std::sync::atomic::Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(1));
                return Some(Ok(()));
            }
            *runs += 1;
        }
        if let Some(gate) = self.work.take()
            && gate.recv().is_err()
        {
            return Some(Err(chunk_store::Error::RolledBack(Box::new(chunk_store::Error::Invalid("stopped")))));
        }
        None
    }

    fn shared(&mut self, requests: Vec<Request>) -> Vec<chunk_store::Result<Reply>> {
        let names = requests
            .iter()
            .map(|request| match request {
                Request::Prepare { operation, .. } => format!("prepare {}", operation.id),
                Request::Commit { commit, .. } => format!("commit {}", commit.operation.id),
            })
            .collect();
        let _ = self.notices.send(Notice::Batch(names));
        if requests.iter().any(|request| matches!(request, Request::Commit { .. }))
            && let Some(gate) = self.batch.take()
        {
            let _ = gate.recv();
        }
        let (mut results, mut run) = (Vec::new(), Vec::new());
        for request in requests {
            let refused = match &request {
                Request::Commit { commit, .. } if commit.operation.id == "rejected" => {
                    Some(chunk_store::Error::Invalid("injected rejection"))
                }
                Request::Commit { commit, .. } if commit.operation.id == "full" => Some(chunk_store::Error::Capacity),
                _ => None,
            };
            if let Some(error) = refused {
                results.extend(self.write(std::mem::take(&mut run)));
                results.push(Err(error));
            } else {
                run.push(request);
            }
        }
        results.extend(self.write(run));
        results
    }

    fn write(&mut self, requests: Vec<Request>) -> Vec<chunk_store::Result<Reply>> {
        let results = self.inner.batch(requests);
        let committed = results.iter().filter(|result| matches!(result, Ok(Reply::Committed(_)))).count();
        self.largest_write.fetch_max(committed, std::sync::atomic::Ordering::SeqCst);
        results
    }
}

impl Storage for ControlledStore {
    fn batch(&mut self, requests: Vec<Request>) -> Vec<chunk_store::Result<Reply>> {
        if self.batched {
            return self.shared(requests);
        }
        let mut results = Vec::new();
        for request in requests {
            let result = match request {
                Request::Prepare { operation, context } => {
                    self.prepare_operation(&operation, context).map(Reply::Prepared)
                }
                Request::Commit { commit, intents, .. } => self.commit_with_jobs(commit, intents).map(Reply::Committed),
            };
            let stop = result.as_ref().is_err_and(|error| !error.rejected());
            results.push(result);
            if stop {
                break;
            }
        }
        results
    }

    fn job_command(&mut self, command: chunk_store::JobCommand) -> chunk_store::Result<chunk_store::Jobs> {
        if matches!(command, chunk_store::JobCommand::Recover) {
            return self.jobs();
        }
        if let Some(gate) = self.scheduling.take() {
            let _ = self.notices.send(Notice::Scheduling);
            let _ = gate.recv();
        }
        Err(chunk_store::Error::Invalid("durable scheduling unsupported"))
    }

    fn install_deployment(&mut self, deployment: &chunk_contract::Deployment) -> chunk_store::Result<Revision> {
        self.inner.install_deployment(deployment)
    }
    fn pending_work(&self) -> chunk_store::Result<Vec<chunk_store::PendingWork>> {
        self.inner.pending_work()
    }
    fn run_work(&mut self, id: u64, transform: &mut chunk_store::Transform<'_>) -> chunk_store::Result<()> {
        if let Some(stalled) = self.stalled() {
            return stalled;
        }
        self.inner.run_work(id, transform)
    }
    fn read_backfill(&mut self, id: u64, rows: usize) -> chunk_store::Result<Option<chunk_store::Backfill>> {
        if let Some(stalled) = self.stalled() {
            return stalled.map(|()| None);
        }
        self.inner.read_backfill(id, rows)
    }
    fn commit_backfill(
        &mut self,
        id: u64,
        batch: &chunk_store::Backfill,
        outputs: &[serde_json::Value],
    ) -> chunk_store::Result<()> {
        self.inner.commit_backfill(id, batch, outputs)
    }
    fn migrations(&self) -> chunk_store::Result<Vec<chunk_contract::Migration>> {
        self.inner.migrations()
    }
    fn contracted(&self) -> chunk_store::Result<Vec<chunk_contract::Migration>> {
        self.inner.contracted()
    }
    fn release_deployment(&mut self, id: &str) -> chunk_store::Result<bool> {
        self.inner.release_deployment(id)
    }

    fn prepare_operation(
        &mut self,
        operation: &Operation,
        context: chunk_store::RetryContext,
    ) -> chunk_store::Result<chunk_store::RetryContext> {
        if let Some(gate) = self.prepares.pop_front() {
            let _ = self.notices.send(Notice::Preparing);
            let _ = gate.recv();
        }
        self.inner.prepare_operation(operation, context)
    }

    fn deployments(&self) -> chunk_store::Result<Vec<chunk_contract::Deployment>> {
        self.inner.deployments()
    }
    fn retiring(&self) -> chunk_store::Result<Vec<String>> {
        self.inner.retiring()
    }
    fn retain_deployment(&mut self, deployment: &chunk_contract::Deployment) -> chunk_store::Result<()> {
        self.inner.retain_deployment(deployment)
    }

    fn apply_schema(&mut self, schema: &DatabaseSchema) -> chunk_store::Result<Revision> {
        self.inner.apply_schema(schema)
    }
    fn snapshot(&mut self) -> chunk_store::Result<Snapshot> {
        if let Some(error) = self.snapshot_failure.take() {
            return Err(chunk_store::Error::Io(error));
        }
        if self.committed > 0
            && let Some(error) = self.snapshot_failure_after_commit.take()
        {
            return Err(chunk_store::Error::Io(error));
        }
        self.inner.snapshot()
    }
    fn outcome(&self, operation: &Operation) -> chunk_store::Result<Option<Outcome>> {
        self.inner.outcome(operation)
    }
    fn epoch(&self) -> chunk_store::Epoch {
        self.inner.epoch()
    }
    fn commit(&mut self, commit: Commit) -> chunk_store::Result<Outcome> {
        if let Some(attempts) = &self.attempts {
            attempts.lock().unwrap().push(commit.result.clone());
        }
        let index = self.committed;
        self.committed += 1;
        let _ = self.notices.send(Notice::Commit(index));
        if let Some(gate) = self.commits.get(index) {
            let _ = gate.recv();
        }
        if self.rejected && index == 0 {
            return Err(chunk_store::Error::Invalid("injected rejection"));
        }
        let outcome = self.inner.commit(commit)?;
        if self.ambiguous && index == 0 {
            return Err(chunk_store::Error::Io(std::io::Error::other("lost acknowledgement")));
        }
        Ok(outcome)
    }
}

struct Controls {
    prepares: Vec<mpsc::Sender<()>>,
    commits: Vec<mpsc::Sender<()>>,
    notices: signals::UnboundedReceiver<Notice>,
}

// Drop gate senders before Backend so a failed assertion cannot strand its join.
struct Harness {
    controls: Controls,
    backend: Backend,
    directory: tempfile::TempDir,
    base: Revision,
}

impl Harness {
    async fn new(ambiguous: bool) -> Self {
        Self::with_failure(ambiguous, false).await
    }

    async fn with_failure(ambiguous: bool, rejected: bool) -> Self {
        Self::with_options(ambiguous, rejected, if rejected { 2 } else { 0 }).await
    }

    async fn with_options(ambiguous: bool, rejected: bool, prepare_gates: usize) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let mut store = open(&directory);
        let base = store.snapshot().unwrap().revision;
        let (commits, receivers): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
        let (notices, receiver) = signals::unbounded_channel();
        let (prepares, prepare_receivers): (Vec<_>, VecDeque<_>) = (0..prepare_gates).map(|_| mpsc::channel()).unzip();
        let store = ControlledStore {
            prepares: prepare_receivers,
            commits: receivers,
            ambiguous,
            rejected,
            ..ControlledStore::new(store, notices)
        };
        // Request memory holds about 67 replies of 1 MB.
        let budgets = crate::Budgets { requests: 64 << 20, ..crate::Budgets::testing() };
        let effects = crate::ActionEffects::new("local".into()).unwrap();
        let backend = Backend::with_budgets("local".into(), Box::new(store), effects, budgets).unwrap();
        backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
        Self { controls: Controls { prepares, commits, notices: receiver }, backend, directory, base }
    }
}

#[tokio::test]
async fn durability_gates_pipeline_queries_and_subscriptions_in_commit_order() {
    let mut harness = Harness::new(false).await;
    let backend = &harness.backend;
    let mut subscription = backend.subscribe(call("get", json!({"id": "p"}))).await.unwrap();
    assert_eq!(value(&subscription.next().await.unwrap()), json!(0));
    let mut first = Box::pin(backend.mutate("first".into(), call("bump", json!({"id": "p"}))));
    pending(first.as_mut()).await;
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
    let mut second = Box::pin(backend.mutate("second".into(), call("bump", json!({"id": "p"}))));
    pending(second.as_mut()).await;
    let independent = backend.query(call("get", json!({"id": "unrelated"}))).await.unwrap();
    assert_eq!(independent.revision, harness.base);
    assert_eq!(value(&independent), json!(0));
    let mut query = Box::pin(backend.query(call("get", json!({"id": "p"}))));
    pending(query.as_mut()).await;
    backend
        .register(DeploymentId::new("other").unwrap(), crate::tests::module(SOURCE), Limits::default())
        .await
        .unwrap();
    pending(first.as_mut()).await;
    pending(second.as_mut()).await;
    pending(query.as_mut()).await;
    let mut next = Box::pin(subscription.next());
    pending(next.as_mut()).await;
    harness.controls.commits[0].send(()).unwrap();
    let first = first.await.unwrap();
    assert_eq!(value(&first), json!(1));
    assert_eq!(first.revision, Revision(harness.base.0 + 1));
    let published = next.await.unwrap();
    assert_eq!(value(&published), json!(1));
    assert_eq!(published.revision, first.revision);
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(1));
    pending(second.as_mut()).await;
    let query = query.await.unwrap();
    assert_eq!(query.revision, first.revision);
    assert_eq!(value(&query), json!(1));
    let mut query = Box::pin(backend.query(call("get", json!({"id":"p"}))));
    pending(query.as_mut()).await;
    harness.controls.commits[1].send(()).unwrap();
    let second = second.await.unwrap();
    assert_eq!(value(&second), json!(2));
    assert_eq!(second.revision, Revision(first.revision.0 + 1));
    let query = query.await.unwrap();
    assert_eq!(query.revision, second.revision);
    assert_eq!(value(&query), json!(2));
    assert_eq!(value(&subscription.next().await.unwrap()), json!(2));
}

#[tokio::test]
async fn duplicate_waiters_share_one_mutation_and_cancelled_waiter_does_not_stage_twice() {
    let mut harness = Harness::new(false).await;
    let mut requests = Vec::new();
    for index in 0..64 {
        let mut request = Box::pin(harness.backend.mutate("same".into(), call("bump", json!({"id": "p"}))));
        pending(request.as_mut()).await;
        if index == 0 {
            // Let preparation finish before the duplicates arrive.
            assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
        }
        requests.push(request);
    }
    drop(requests.remove(0));
    harness.controls.commits[0].send(()).unwrap();
    for request in requests {
        let result = request.await.unwrap();
        assert_eq!(value(&result), json!(1));
        assert_eq!(result.revision, Revision(harness.base.0 + 1));
    }
    let result = harness.backend.query(call("get", json!({"id": "p"}))).await.unwrap();
    assert_eq!(value(&result), json!(1));
}

#[tokio::test]
async fn query_replies_waiting_for_a_stalled_commit_hold_request_memory() {
    let mut harness = Harness::new(false).await;
    let large = DeploymentId::new("large").unwrap();
    let source = format!(
        "{SOURCE} export function large(ctx) {{ return ctx.db.get('profiles','p') ? 'x'.repeat(1000000) : ''; }}"
    );
    harness.backend.register(large.clone(), crate::tests::module(&source), Limits::default()).await.unwrap();
    let mut stalled = Box::pin(harness.backend.mutate("stalled".into(), call("bump", json!({"id": "p"}))));
    pending(stalled.as_mut()).await;
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
    // Each 1 MB reply reads the staged write, so it waits for the commit; the harness's 64 MiB holds about 67.
    let queries: Vec<_> = (0..100)
        .map(|_| {
            let backend = harness.backend.clone();
            let call = Call { deployment: large.clone(), ..call("large", json!({})) };
            tokio::spawn(async move { backend.query(call).await })
        })
        .collect();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    while queries.iter().filter(|query| query.is_finished()).count() < 30 {
        assert!(tokio::time::Instant::now() < deadline, "retained replies were not charged");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    harness.controls.commits[0].send(()).unwrap();
    stalled.await.unwrap();
    let mut delivered = 0;
    for query in queries {
        match query.await.unwrap() {
            Ok(_) => delivered += 1,
            Err(error) => assert!(matches!(error, Error::Overloaded(Limit::RequestMemory)), "{error}"),
        }
    }
    assert!((1..=70).contains(&delivered), "{delivered} replies delivered");
}

#[tokio::test]
async fn ambiguous_commit_stops_the_suffix_and_restart_recovers_once() {
    let mut harness = Harness::new(true).await;
    let mut first = Box::pin(harness.backend.mutate("first".into(), call("bump", json!({"id": "p"}))));
    pending(first.as_mut()).await;
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
    let mut second = Box::pin(harness.backend.mutate("second".into(), call("bump", json!({"id": "p"}))));
    pending(second.as_mut()).await;
    harness
        .backend
        .register(DeploymentId::new("barrier").unwrap(), crate::tests::module(SOURCE), Limits::default())
        .await
        .unwrap();
    harness.controls.commits[0].send(()).unwrap();
    assert!(matches!(first.await, Err(Error::CommitFailed)));
    assert!(matches!(second.await, Err(Error::CommitFailed)));
    assert!(matches!(harness.backend.query(call("get", json!({"id": "p"}))).await, Err(Error::CommitFailed)));
    let Harness { controls, backend, directory, .. } = harness;
    drop(controls);
    drop(backend);
    let mut store = open(&directory);
    let snapshot = store.snapshot().unwrap();
    assert_eq!(snapshot.get(&DocumentKey::new("profiles", "p").unwrap()).unwrap().unwrap().value, json!({"coins": 1}));
    let backend = Backend::new("local".into(), Box::new(store)).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let recovered = backend.mutate("first".into(), call("bump", json!({"id": "p"}))).await.unwrap();
    assert_eq!(value(&recovered), json!(1));
    let mut changed = call("bump", json!({"id": "p"}));
    changed.caller = json!({"player": "someone else"}).into();
    assert!(
        matches!(backend.mutate("first".into(), changed).await, Err(Error::Storage(error)) if matches!(error.as_ref(), chunk_store::Error::OperationMismatch))
    );
    assert_eq!(value(&backend.mutate("second".into(), call("bump", json!({"id": "p"}))).await.unwrap()), json!(2));
}

#[tokio::test]
async fn system_post_commit_snapshot_failure_stops_lane_and_app_calls() {
    let directory = tempfile::tempdir().unwrap();
    let (notices, _) = signals::unbounded_channel();
    let store = ControlledStore {
        snapshot_failure_after_commit: Some(std::io::Error::other("post-commit snapshot failed")),
        ..ControlledStore::new(open(&directory), notices)
    };
    let backend = Backend::new("local".into(), Box::new(store)).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let system = backend.system();
    let schema = serde_json::from_value(json!({
        "chunk_claims": {"fields": {"player": {"schema": {"type": "string"}}}}
    }))
    .unwrap();
    system.open(schema).unwrap();
    let key = DocumentKey::new("chunk_claims", "claim").unwrap();
    let document = json!({"player": "alex"});
    let write = chunk_store::Write { key: key.clone(), value: Some(document.clone()) };
    let _ = system.commit(0, move |_| Ok(vec![write]));

    // A second lane request also waits until the first request's engine event has been sent.
    let next = system.commit(0, |_| Ok(Vec::new()));
    let stopped = system.stopped();
    let query = backend.query(call("get", json!({"id": "p"}))).await;
    drop(system);
    drop(backend);

    let snapshot = open(&directory).snapshot().unwrap();
    assert_eq!(snapshot.get(&key).unwrap().unwrap().value, document);
    assert!(matches!(query, Err(Error::CommitFailed | Error::Closed)), "app query survived snapshot failure");
    assert!(stopped, "system lane stayed open after a durable commit's snapshot failed");
    assert!(matches!(next, Err(Error::CommitFailed | Error::Closed)));
}

#[test]
fn failed_initialization_returns_instead_of_hanging() {
    let directory = tempfile::tempdir().unwrap();
    let (notices, _) = signals::unbounded_channel();
    let store = ControlledStore {
        snapshot_failure: Some(std::io::Error::other("initial snapshot failed")),
        ..ControlledStore::new(open(&directory), notices)
    };
    let (done, result) = mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let _guard = runtime.enter();
        let _ = done.send(Backend::new("local".into(), Box::new(store)).is_err());
    });
    assert!(result.recv_timeout(std::time::Duration::from_secs(10)).expect("backend construction hung"));
}

#[tokio::test]
async fn fatal_system_commit_failure_stops_lane_and_app_calls() {
    let directory = tempfile::tempdir().unwrap();
    let (notices, _) = signals::unbounded_channel();
    let store = ControlledStore { ambiguous: true, ..ControlledStore::new(open(&directory), notices) };
    let backend = Backend::new("local".into(), Box::new(store)).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let system = backend.system();
    let schema = serde_json::from_value(json!({
        "chunk_claims": {"fields": {"player": {"schema": {"type": "string"}}}}
    }))
    .unwrap();
    system.open(schema).unwrap();
    let write = chunk_store::Write {
        key: DocumentKey::new("chunk_claims", "claim").unwrap(),
        value: Some(json!({"player": "alex"})),
    };
    assert!(system.commit(0, move |_| Ok(vec![write])).is_err());
    // The commit thread handles this after it notified the engine of the first failure.
    assert!(matches!(system.commit(0, |_| Ok(Vec::new())), Err(Error::CommitFailed)));
    assert!(system.stopped());
    assert!(matches!(backend.query(call("get", json!({"id": "p"}))).await, Err(Error::CommitFailed)));
}

#[tokio::test]
async fn subscriptions_track_empty_ranges_and_update_dependencies_when_results_match() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::new("local".into(), Box::new(open(&directory))).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    for (key, document) in
        [("a", json!({"coins": 1})), ("b", json!({"coins": 1})), ("selector", json!({"selected": "a"}))]
    {
        backend.mutate(key.into(), call("put", json!({"id": key, "value": document}))).await.unwrap();
    }
    let mut selected = backend.subscribe(call("selected", json!({}))).await.unwrap();
    assert_eq!(value(&selected.next().await.unwrap()), json!(1));
    backend.mutate("switch".into(), call("put", json!({"id": "selector", "value": {"selected": "b"}}))).await.unwrap();
    backend.mutate("bump-b".into(), call("bump", json!({"id": "b"}))).await.unwrap();
    assert_eq!(value(&selected.next().await.unwrap()), json!(2));
    let mut range = backend.subscribe(call("scan", json!({}))).await.unwrap();
    assert_eq!(value(&range.next().await.unwrap()), json!([]));
    backend.mutate("insert".into(), call("put", json!({"id": "x", "value": {"coins": 3}}))).await.unwrap();
    assert_eq!(value(&range.next().await.unwrap()), json!([["x", {"coins": 3}]]));
    backend.mutate("remove".into(), call("remove", json!({"id": "x"}))).await.unwrap();
    assert_eq!(value(&range.next().await.unwrap()), json!([]));
    assert!(matches!(backend.release(id()).await, Err(Error::Busy)));
    drop(selected);
    drop(range);
    assert!(backend.release(id()).await.unwrap());
}

#[tokio::test]
async fn rejected_commit_drains_suffix_before_reusing_revisions() {
    let mut harness = Harness::with_failure(false, true).await;
    let backend = &harness.backend;
    let mut watch = backend.subscribe(call("get", json!({"id":"p"}))).await.unwrap();
    watch.next().await.unwrap();
    let mut first = Box::pin(backend.mutate("a".into(), call("bump", json!({"id":"p"}))));
    pending(first.as_mut()).await;
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Preparing);
    let mut second = Box::pin(backend.mutate("b".into(), call("bump", json!({"id":"p"}))));
    pending(second.as_mut()).await;
    backend.query(call("get", json!({"id":"other"}))).await.unwrap();
    // The system lane's wake ends b's prepare batch, which a's commit could otherwise join, holding back b's reply.
    let system = backend.system();
    let opening = tokio::task::spawn_blocking({
        let system = system.clone();
        move || system.open(DatabaseSchema::new())
    });
    while system.queued() == 0 {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    harness.controls.prepares[0].send(()).unwrap();
    opening.await.unwrap().unwrap();
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Preparing);
    // With b's preparation held, a's commit queues before this scheduling command.
    // Scheduling ends its batch, so b's commit must belong to a later batch.
    staged(backend, 1, first.as_mut()).await;
    let mut boundary = Box::pin(backend.acknowledge_wake(0, None));
    pending(boundary.as_mut()).await;
    backend.query(call("get", json!({"id":"other"}))).await.unwrap();
    harness.controls.prepares[1].send(()).unwrap();
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
    // b's prepare reply precedes a's rejection, so the actor stages the suffix first.
    staged(backend, 2, second.as_mut()).await;
    harness.controls.commits[0].send(()).unwrap();
    assert!(matches!(first.await, Err(Error::Retry)));
    assert!(matches!(second.await, Err(Error::Retry)));
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(1));
    // Only the held suffix commit may keep recovery active during the Busy check.
    assert!(boundary.await.is_err());
    assert_eq!(value(&backend.query(call("get", json!({"id":"p"}))).await.unwrap()), json!(0));
    assert!(matches!(backend.mutate("c".into(), call("bump", json!({"id":"p"}))).await, Err(Error::Busy)));
    harness.controls.commits[1].send(()).unwrap();
    let result = loop {
        match backend.mutate("c".into(), call("bump", json!({"id":"p"}))).await {
            Err(Error::Busy) => tokio::task::yield_now().await,
            result => break result.unwrap(),
        }
    };
    assert_eq!(value(&result), json!(1));
    assert_eq!(result.revision, Revision(harness.base.0 + 1));
    assert_eq!(value(&watch.next().await.unwrap()), json!(1));
}

#[tokio::test]
async fn invalid_results_leave_backend_usable_and_watches_recover_from_data_errors() {
    let directory = tempfile::tempdir().unwrap();
    let backend = Backend::new("local".into(), Box::new(open(&directory))).unwrap();
    let source = format!(
        "{SOURCE} export function strict(ctx) {{ return ctx.db.get('profiles','p').coins; }} export function invalid(ctx,args) {{ ctx.db.put('profiles','p',{{coins:99}}); return args.deep ? Array.from({{length:130}}).reduce(v=>[v],null) : '\\ud800'; }}"
    );
    backend.register(id(), crate::tests::module(&source), Limits::default()).await.unwrap();
    for deep in [true, false] {
        assert!(backend.mutate(format!("bad-{deep}"), call("invalid", json!({"deep":deep}))).await.is_err());
        assert_eq!(value(&backend.query(call("get", json!({"id":"p"}))).await.unwrap()), json!(0));
    }
    backend.mutate("put".into(), call("put", json!({"id":"p","value":{"coins":3}}))).await.unwrap();
    let mut watch = backend.subscribe(call("strict", json!({}))).await.unwrap();
    assert_eq!(value(&watch.next().await.unwrap()), json!(3));
    backend.mutate("delete".into(), call("remove", json!({"id":"p"}))).await.unwrap();
    assert!(matches!(watch.next().await, Err(Error::Execution(_))));
    backend.mutate("restore".into(), call("put", json!({"id":"p","value":{"coins":3}}))).await.unwrap();
    assert_eq!(value(&watch.next().await.unwrap()), json!(3));
    let next = DeploymentId::new("next").unwrap();
    backend
        .register(
            next.clone(),
            crate::tests::module(&format!("{SOURCE} export function unused() {{ return 99; }}")),
            Limits::default(),
        )
        .await
        .unwrap();
    let mut retry = call("put", json!({"id":"p","value":{"coins":3}}));
    retry.deployment = next;
    let outcome = backend.mutate("put".into(), retry).await.unwrap();
    assert!(outcome.revision < backend.query(call("get", json!({"id":"p"}))).await.unwrap().revision);
}

#[tokio::test]
async fn foreground_queries_run_between_subscription_reevaluations() {
    let directory = tempfile::tempdir().unwrap();
    // One read engine, so the query competes with every rerun.
    let backend = Backend::with_workers("local".into(), Box::new(open(&directory)), 1, 1).unwrap();
    let source = format!(
        "{SOURCE} export function slow(ctx, args) {{ const value=ctx.db.get('profiles','p'); if(value) {{ let n=args.n; for(let i=0;i<4000000;i++) n += Math.sqrt(i); return n; }} return 0; }}"
    );
    backend.register(id(), crate::tests::module(&source), Limits::default()).await.unwrap();
    let mut watches = Vec::new();
    for n in 0..16 {
        let mut watch = backend.subscribe(call("slow", json!({ "n": n }))).await.unwrap();
        watch.next().await.unwrap();
        watches.push(watch);
    }
    backend.mutate("start".into(), call("bump", json!({"id":"p"}))).await.unwrap();
    // Each rerun takes tens of milliseconds; the query queues during the first and runs next.
    backend.query(call("get", json!({"id":"p"}))).await.unwrap();
    let mut rerun = 0;
    let mut pending = Vec::new();
    for mut watch in watches {
        match tokio::time::timeout(std::time::Duration::ZERO, watch.next()).await {
            Ok(update) => {
                update.unwrap();
                rerun += 1;
            }
            Err(_) => pending.push(watch),
        }
    }
    assert!(rerun <= 2, "foreground query waited for {rerun} of 16 reruns");
    for watch in &mut pending {
        watch.next().await.unwrap();
    }
}

#[tokio::test]
async fn indexed_reads_merge_both_overlays_and_invalidate_old_and_new_keys() {
    let directory = tempfile::tempdir().unwrap();
    let (notices, mut notice) = signals::unbounded_channel();
    let (scheduling, scheduling_gate) = mpsc::channel();
    let (commits, gates): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let store = ControlledStore {
        scheduling: Some(scheduling_gate),
        commits: gates,
        ..ControlledStore::new(open(&directory), notices)
    };
    // One mutation worker runs the two mutations in arrival order, the second on the first's staged writes.
    let backend = Backend::with_workers("local".into(), Box::new(store), 4, 1).unwrap();
    backend.register(id(), crate::tests::module(SOURCE), Limits::default()).await.unwrap();
    let barrier = || backend.query(call("get", json!({"id":"unrelated"})));
    let mut watch = backend.subscribe(call("indexed", json!({}))).await.unwrap();
    assert_eq!(value(&watch.next().await.unwrap()), json!([]));
    // Both prepares share one durable write, so both mutations stage before either commits.
    let mut blocker = Box::pin(backend.acknowledge_wake(0, None));
    pending(blocker.as_mut()).await;
    assert_eq!(notice.recv().await.unwrap(), Notice::Scheduling);
    let mut seed = Box::pin(backend.mutate("seed-index".into(), call("seedIndex", json!({}))));
    pending(seed.as_mut()).await;
    let mut shift = Box::pin(backend.mutate("shift-index".into(), call("shiftIndex", json!({}))));
    pending(shift.as_mut()).await;
    barrier().await.unwrap();
    scheduling.send(()).unwrap();
    assert!(blocker.await.is_err());
    assert_eq!(notice.recv().await.unwrap(), Notice::Commit(0));
    backend.staged(2).await;
    let mut query = Box::pin(backend.query(call("indexed", json!({}))));
    pending(query.as_mut()).await;
    commits[0].send(()).unwrap();
    assert_eq!(notice.recv().await.unwrap(), Notice::Commit(1));
    pending(query.as_mut()).await;
    pending(shift.as_mut()).await;
    commits[1].send(()).unwrap();
    seed.await.unwrap();
    assert_eq!(value(&shift.await.unwrap()), json!([["c", {"coins":3}]]));
    assert_eq!(value(&query.await.unwrap()), json!([["c", {"coins":3}]]));
    // Subscribers see the seeded state only if the two commits were written separately.
    let mut published = value(&watch.next().await.unwrap());
    if published == json!([["a", {"coins":1}]]) {
        published = value(&watch.next().await.unwrap());
    }
    assert_eq!(published, json!([["c", {"coins":3}]]));
    backend.mutate("leave-range".into(), call("put", json!({"id":"c", "value":{"coins":9}}))).await.unwrap();
    assert_eq!(value(&watch.next().await.unwrap()), json!([]));
    backend.mutate("enter-range".into(), call("put", json!({"id":"z", "value":{"coins":2}}))).await.unwrap();
    assert_eq!(value(&watch.next().await.unwrap()), json!([["z", {"coins":2}]]));
}

#[tokio::test]
async fn rejected_operation_preserves_time_seed_and_deployment_across_restart() {
    let directory = tempfile::tempdir().unwrap();
    let attempts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (notices, _) = signals::unbounded_channel();
    let store = ControlledStore {
        rejected: true,
        attempts: Some(attempts.clone()),
        ..ControlledStore::new(open(&directory), notices)
    };
    let source = "export function attempt(ctx) { ctx.db.put('profiles','p',{coins:1}); return {time:Date.now(), random:Math.random(), id:crypto.randomUUID()}; }";
    let backend = Backend::new("local".into(), Box::new(store)).unwrap();
    backend.register(id(), crate::tests::module(source), Limits::default()).await.unwrap();
    assert!(matches!(backend.mutate("stable".into(), call("attempt", Value::Null)).await, Err(Error::Retry)));
    drop(backend);
    let backend = Backend::new("local".into(), Box::new(open(&directory))).unwrap();
    backend.register(id(), crate::tests::module(source), Limits::default()).await.unwrap();
    let other = DeploymentId::new("different").unwrap();
    backend.register(other.clone(), crate::tests::module(source), Limits::default()).await.unwrap();
    let mut changed = call("attempt", Value::Null);
    changed.deployment = other;
    assert!(
        matches!(backend.mutate("stable".into(), changed).await, Err(Error::Storage(error)) if matches!(error.as_ref(), chunk_store::Error::OperationMismatch))
    );
    let recovered = backend.mutate("stable".into(), call("attempt", Value::Null)).await.unwrap();
    assert_eq!(value(&recovered), attempts.lock().unwrap()[0]);
    assert_eq!(
        backend.mutate("stable".into(), call("attempt", Value::Null)).await.unwrap().revision,
        recovered.revision
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_stops_both_wait_for_a_pending_commit() {
    let mut harness = Harness::new(false).await;
    let mut first = Box::pin(harness.backend.mutate("first".into(), call("bump", json!({"id": "p"}))));
    pending(first.as_mut()).await;
    assert_eq!(harness.controls.notices.recv().await.unwrap(), Notice::Commit(0));
    let returned = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stoppers: Vec<_> = (0..2)
        .map(|_| {
            let (backend, returned) = (harness.backend.clone(), returned.clone());
            std::thread::spawn(move || {
                backend.stop();
                returned.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            })
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert_eq!(returned.load(std::sync::atomic::Ordering::SeqCst), 0, "a stop returned before the pending commit");
    harness.controls.commits[0].send(()).unwrap();
    for stopper in stoppers {
        stopper.join().unwrap();
    }
    assert_eq!(first.await.unwrap().revision, Revision(harness.base.0 + 1));
}

#[tokio::test]
async fn activation_installs_schema_and_release_is_durable_after_references_drain() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("activation.db");
    let backend = Backend::new("local".into(), Box::new(SqliteStore::open(&path, "local").unwrap())).unwrap();
    backend.deploy(deployment("old")).await.unwrap();
    let call = |version: &str, function: &str| Call {
        deployment: DeploymentId::new(version).unwrap(),
        function: function.into(),
        arguments: serde_json::Value::Null.into(),
        caller: serde_json::Value::Null.into(),
    };
    let first = backend.mutate("first".into(), call("old", "increment")).await.unwrap();
    let mut next = deployment("new");
    next.tables
        .get_mut("counters")
        .unwrap()
        .fields
        .insert("label".into(), serde_json::from_value(json!({"schema":{"type":"string"},"optional":true})).unwrap());
    next.tables.get_mut("counters").unwrap().indexes.insert("by_value".into(), vec!["value".into()]);
    backend.deploy(next.clone()).await.unwrap();
    let mut group = backend.subscribe_group(vec![call("old", "get"), call("new", "get")]).await.unwrap();
    let initial = group.next().await.unwrap();
    assert!(initial.revision > first.revision);
    assert!(matches!(backend.release(DeploymentId::new("old").unwrap()).await, Err(crate::Error::Busy)));
    let second = backend.mutate("second".into(), call("new", "increment")).await.unwrap();
    let update = group.next().await.unwrap();
    assert_eq!(update.revision, second.revision);
    assert_eq!(update.results[0].as_ref().unwrap(), "2");
    assert_eq!(update.results[1].as_ref().unwrap(), "2");
    let mut bad = next.clone();
    bad.id = "bad".into();
    bad.tables.get_mut("counters").unwrap().fields.get_mut("value").unwrap().schema = chunk_contract::Schema::String;
    assert!(matches!(backend.deploy(bad).await, Err(crate::Error::Contract)));
    assert!(backend.query(call("bad", "get")).await.is_err());
    assert_eq!(&*backend.query(call("old", "get")).await.unwrap().json, "2");
    assert!(matches!(backend.mutate("failed-old".into(), call("old", "badResult")).await, Err(crate::Error::Contract)));
    drop(group);
    assert!(backend.release(DeploymentId::new("old").unwrap()).await.unwrap());
    assert!(matches!(backend.deploy(deployment("old")).await, Err(crate::Error::Contract)));
    assert_eq!(&*backend.query(call("new", "get")).await.unwrap().json, "2");
    drop(backend);
    let backend = Backend::new("local".into(), Box::new(SqliteStore::open(&path, "local").unwrap())).unwrap();
    assert!(backend.query(call("old", "get")).await.is_err());
    assert!(backend.query(call("bad", "get")).await.is_err());
    assert_eq!(&*backend.query(call("new", "get")).await.unwrap().json, "2");
    assert!(matches!(backend.deploy(integration::changed("old")).await, Err(crate::Error::Contract)));
    assert_eq!(backend.mutate("first".into(), call("new", "increment")).await.unwrap().revision, first.revision);
    assert!(matches!(backend.mutate("failed-old".into(), call("new", "badResult")).await,
            Err(crate::Error::Storage(error)) if matches!(error.as_ref(), chunk_store::Error::OperationMismatch)));
    assert!(backend.mutate("bad-result".into(), call("new", "badResult")).await.is_err());
    assert_eq!(&*backend.query(call("new", "get")).await.unwrap().json, "2");
}

#[tokio::test]
async fn activation_failing_before_commit_keeps_the_previous_deployment_serving() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rollback.db");
    let store = SqliteStore::open(&path, "local").unwrap();
    // A table the store does not track makes the next deployment's DDL fail inside its transaction.
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE extras (x)").unwrap();
    let backend = Backend::new("local".into(), Box::new(store)).unwrap();
    backend.deploy(deployment("old")).await.unwrap();
    let call = |function: &str| Call {
        deployment: DeploymentId::new("old").unwrap(),
        function: function.into(),
        arguments: serde_json::Value::Null.into(),
        caller: serde_json::Value::Null.into(),
    };
    backend.mutate("first".into(), call("increment")).await.unwrap();
    let mut next = deployment("new");
    next.tables.insert(
        "extras".into(),
        serde_json::from_value(json!({"fields": {"x": {"schema": {"type": "integer"}}}})).unwrap(),
    );
    assert!(matches!(backend.deploy(next).await,
            Err(crate::Error::Storage(error)) if matches!(error.as_ref(), chunk_store::Error::RolledBack(_))));
    assert_eq!(&*backend.query(call("get")).await.unwrap().json, "1");
    assert_eq!(&*backend.mutate("second".into(), call("increment")).await.unwrap().json, "2");
}

/// What every test in this process has logged through `console`.
pub(crate) fn console_logs() -> String {
    static LOGS: std::sync::OnceLock<std::sync::Arc<std::sync::Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    let logs = LOGS.get_or_init(|| {
        let logs = std::sync::Arc::<std::sync::Mutex<Vec<u8>>>::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || Capture(writer.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        logs
    });
    String::from_utf8_lossy(&logs.lock().unwrap()).into_owned()
}
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl std::io::Write for Capture {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

mod actions;
mod batching;
mod context;
mod documents;
mod effects;
mod integration;
mod jobs;
mod limits;
mod migrations;
mod readiness;
pub(crate) mod remote;
mod subscriptions;
mod tenants;
