//! Backends whose modules run on a function runner over loopback.

use std::{
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::Duration,
};

use crate::engine::DeploymentId;
use chunk_contract::{Contracts, Deployment, Function, FunctionKind, RuntimeProfile, Schema, Visibility};
use chunk_store::SqliteStore;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{ActionEffects, Backend, Call, Error, Executor};

const KEY: &[u8] = b"test runner key";

/// A runner serving on its own threads, as a separate process would.
pub(crate) struct TestRunner {
    address: SocketAddr,
    config: chunk_runner::Config,
    runner: Arc<chunk_runner::Runner>,
    stop: CancellationToken,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl TestRunner {
    pub fn start() -> Self {
        Self::with(config())
    }

    pub fn with(config: chunk_runner::Config) -> Self {
        Self::bind(SocketAddr::from(([127, 0, 0, 1], 0)), config)
    }

    fn bind(address: SocketAddr, config: chunk_runner::Config) -> Self {
        let runtime = chunk_runner::runtime(&config).unwrap();
        let runner = Arc::new(chunk_runner::Runner::new(config.clone()).unwrap());
        let stop = CancellationToken::new();
        let (bound, address_of) = std::sync::mpsc::channel();
        let (serving, stopping) = (runner.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind(address).await.unwrap();
                bound.send(listener.local_addr().unwrap()).unwrap();
                serving.serve(listener, stopping).await.unwrap();
            });
        });
        let address = address_of.recv().unwrap();
        Self { address, config, runner, stop, thread: Some(thread) }
    }

    /// Stops the runner, ending its streams at once, and starts a new one with no modules at the same address.
    pub fn restart(&mut self) {
        self.shut_down();
        *self = Self::bind(self.address, self.config.clone());
    }

    pub fn shut_down(&mut self) {
        self.stop.cancel();
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }

    pub fn executor(&self) -> Executor {
        self.executor_as("test")
    }

    /// Runs modules here as `environment`, with its credential.
    pub fn executor_as(&self, environment: &str) -> Executor {
        let endpoint = format!("http://{}", self.address);
        Executor::Remote { endpoint, credential: chunk_runner::credential(KEY, environment) }
    }

    pub fn live(&self) -> usize {
        self.runner.live()
    }

    /// A backend over `store` whose modules run on this runner.
    pub fn backend(&self, store: SqliteStore) -> Backend {
        self.backend_as("test", store)
    }

    /// `environment`'s backend over `store`, whose modules run on this runner.
    pub fn backend_as(&self, environment: &str, store: SqliteStore) -> Backend {
        let effects = ActionEffects::new(environment.into()).unwrap().with_executor(self.executor_as(environment));
        Backend::with_action_effects(environment.into(), Box::new(store), effects).unwrap()
    }
}

impl Drop for TestRunner {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// A runner's default limits, under the key test credentials are signed with.
pub(crate) fn config() -> chunk_runner::Config {
    chunk_runner::Config::new(KEY.to_vec())
}

/// What each live action reserves from the action budget, in the process or on the function runner tests run with.
pub(super) fn action_bytes() -> usize {
    if std::env::var_os("CHUNK_TEST_FUNCTION_RUNNER").is_some() {
        crate::limits::REMOTE_ACTION_BYTES
    } else {
        crate::limits::ACTION_HEAP_BYTES
    }
}

/// Where tests' modules run unless a test says: in process, or on one runner the test process shares when
/// `CHUNK_TEST_FUNCTION_RUNNER` is set, so the whole suite can run remotely.
pub(crate) fn ambient() -> Executor {
    static RUNNER: OnceLock<Option<TestRunner>> = OnceLock::new();
    let runner = RUNNER.get_or_init(|| {
        std::env::var_os("CHUNK_TEST_FUNCTION_RUNNER").map(|_| {
            let mut config = config();
            config.instances = 256;
            config.instances_per_environment = 256;
            config.streams_per_environment = 1024;
            TestRunner::bind(SocketAddr::from(([127, 0, 0, 1], 0)), config)
        })
    });
    runner.as_ref().map_or(Executor::InProcess, TestRunner::executor)
}

const SOURCE: &str = r"
export function get(ctx) { return ctx.db.get('counts','n')?.value ?? 0; }
export function bump(ctx) {
  const value = get(ctx) + 1;
  ctx.db.put('counts', 'n', {value});
  console.log('bumped to ' + value);
  return value;
}
export function spin(ctx, n) {
  const value = get(ctx) + 1;
  ctx.db.put('counts', 'n', {value});
  let sum = 0;
  for (let i = 0; i < n; i++) sum = (sum + i) % 7;
  return value + sum * 0;
}
export function spinQuery(ctx) { while (true) {} }
export function flow(ctx, milliseconds) {
  ctx.runMutation('bump', null);
  ctx.sleep(milliseconds);
  ctx.runMutation('bump', null);
  return ctx.runQuery('get', null) + Math.floor(Math.random() * 0) + (Date.now() > 0 ? 0 : 1);
}
";

fn deployment() -> Deployment {
    let function = |name: &str, kind, arguments| {
        let function =
            Function { kind, visibility: Visibility::Public, export: name.into(), arguments, result: Schema::Integer };
        (name.into(), function)
    };
    Deployment {
        contracts: Contracts::default(),
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: RuntimeProfile::WasmV1,
        id: "remote".into(),
        module: crate::tests::module(SOURCE),
        tables: serde_json::from_value(json!({"counts":{"fields":{"value":{"schema":{"type":"integer"}}}}})).unwrap(),
        functions: [
            function("get", FunctionKind::Query, Schema::Null),
            function("spinQuery", FunctionKind::Query, Schema::Null),
            function("bump", FunctionKind::Mutation, Schema::Null),
            function("spin", FunctionKind::Mutation, Schema::Integer),
            function("flow", FunctionKind::Action, Schema::Integer),
        ]
        .into(),
    }
}

fn call(function: &str, arguments: Value) -> Call {
    Call {
        deployment: DeploymentId::new("remote").unwrap(),
        function: function.into(),
        arguments: arguments.into(),
        caller: json!({"player": "alex"}).into(),
    }
}

async fn served(runner: &TestRunner, directory: &tempfile::TempDir) -> Backend {
    let backend = runner.backend(SqliteStore::open(directory.path().join("remote.db"), "test").unwrap());
    backend.deploy(deployment()).await.unwrap();
    backend
}

async fn count(backend: &Backend) -> i64 {
    serde_json::from_str(&backend.query(call("get", Value::Null)).await.unwrap().json).unwrap()
}

async fn eventually(mut condition: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the condition held in time");
}

#[tokio::test]
async fn queries_mutations_subscriptions_and_actions_run_on_the_runner() {
    let directory = tempfile::tempdir().unwrap();
    let mut runner = TestRunner::start();
    let backend = served(&runner, &directory).await;
    let mut updates = backend.subscribe(call("get", Value::Null)).await.unwrap();
    assert_eq!(&*updates.next().await.unwrap().json, "0");

    assert_eq!(&*backend.mutate("one".into(), call("bump", Value::Null)).await.unwrap().json, "1");
    assert_eq!(&*updates.next().await.unwrap().json, "1");
    let id = backend.allocate_action_id().await.unwrap();
    let outcome = backend.start_action(id, call("flow", json!(0))).await.unwrap().outcome().await.unwrap();
    assert_eq!(&*outcome, "3");
    assert_eq!(count(&backend).await, 3);

    // Without its runner, the backend can't run a function.
    runner.shut_down();
    let error = backend.query(call("get", Value::Null)).await.unwrap_err();
    assert!(matches!(&error, Error::Execution(error) if matches!(**error, crate::ExecutionError::Deadline)), "{error}");
}

#[tokio::test]
async fn an_action_resumes_on_a_new_runner_without_repeating_its_effects() {
    let directory = tempfile::tempdir().unwrap();
    let mut runner = TestRunner::start();
    let backend = served(&runner, &directory).await;
    let id = backend.allocate_action_id().await.unwrap();
    let mut action = backend.start_action(id, call("flow", json!(1000))).await.unwrap();
    while count(&backend).await == 0 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The action is asleep in core; its runner goes away and a new one, without its module, takes over.
    runner.restart();
    assert_eq!(&*action.outcome().await.unwrap(), "2");
    assert_eq!(count(&backend).await, 2);
}

#[tokio::test]
async fn a_mutation_cut_off_by_its_runner_commits_once_on_the_next() {
    let directory = tempfile::tempdir().unwrap();
    let mut runner = TestRunner::start();
    let backend = served(&runner, &directory).await;
    let mutation = tokio::spawn({
        let backend = backend.clone();
        async move { backend.mutate("spin".into(), call("spin", json!(500_000))).await }
    });
    eventually(|| runner.live() == 1).await;
    runner.restart();
    assert_eq!(&*mutation.await.unwrap().unwrap().json, "1");
    assert_eq!(count(&backend).await, 1);
}

#[tokio::test]
async fn a_dropped_query_stops_its_instance_on_the_runner() {
    let directory = tempfile::tempdir().unwrap();
    let runner = TestRunner::start();
    let backend = served(&runner, &directory).await;
    let query = tokio::spawn({
        let backend = backend.clone();
        async move { backend.query(call("spinQuery", Value::Null)).await }
    });
    eventually(|| runner.live() == 1).await;
    query.abort();
    // Well before the query's one-second deadline.
    tokio::time::timeout(Duration::from_millis(500), async {
        while runner.live() != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the runner stopped the instance");
}
