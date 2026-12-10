//! Several environments' cores sharing one function runner.

use std::time::{Duration, Instant};

use chunk_contract::{Contracts, Deployment, Function, FunctionKind, RuntimeProfile, Schema, Visibility};
use chunk_store::SqliteStore;
use serde_json::{Value, json};

use super::remote::{TestRunner, config};
use crate::{Backend, Call, engine::DeploymentId};

const SOURCE: &str = r"
export function get(ctx) { return ctx.db.get('counts','n')?.value ?? 0; }
export function bump(ctx) {
  const value = get(ctx) + 1;
  ctx.db.put('counts', 'n', {value});
  return value;
}
export function scan(ctx, rows) {
  for (let i = 0; i < rows; i++) ctx.db.get('rows', String(i));
  return bump(ctx);
}
export function spin(ctx) { while (true) {} }
export function park(ctx, milliseconds) { ctx.sleep(milliseconds); return 0; }
export function nap(ctx, milliseconds) {
  ctx.runMutation('bump', null);
  ctx.sleep(milliseconds);
  ctx.runMutation('bump', null);
  return ctx.runQuery('get', null);
}
export function grind(ctx, iterations) {
  ctx.runMutation('bump', null);
  let sum = 0;
  for (let i = 0; i < iterations; i++) sum = (sum + i) % 7;
  ctx.runMutation('bump', null);
  return ctx.runQuery('get', null) + sum * 0;
}
";

/// The deployment every environment runs; `tag` changes its module's bytes.
fn deployment(tag: &str) -> Deployment {
    let function = |name: &str, kind, arguments| {
        let function =
            Function { kind, visibility: Visibility::Public, export: name.into(), arguments, result: Schema::Integer };
        (name.into(), function)
    };
    Deployment {
        contracts: Contracts::default(),
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: RuntimeProfile::WasmV1,
        id: "tenant".into(),
        module: crate::tests::module(&format!("{SOURCE}\nexport function tag() {{ return '{tag}'; }}")),
        tables: serde_json::from_value(json!({
            "counts": {"fields": {"value": {"schema": {"type": "integer"}}}},
            "rows": {"fields": {"value": {"schema": {"type": "integer"}}}},
        }))
        .unwrap(),
        functions: [
            function("get", FunctionKind::Query, Schema::Null),
            function("spin", FunctionKind::Query, Schema::Null),
            function("bump", FunctionKind::Mutation, Schema::Null),
            function("scan", FunctionKind::Mutation, Schema::Integer),
            function("park", FunctionKind::Action, Schema::Integer),
            function("nap", FunctionKind::Action, Schema::Integer),
            function("grind", FunctionKind::Action, Schema::Integer),
        ]
        .into(),
    }
}

fn call(function: &str, arguments: Value) -> Call {
    Call {
        deployment: DeploymentId::new("tenant").unwrap(),
        function: function.into(),
        arguments: arguments.into(),
        caller: json!({"player": "alex"}).into(),
    }
}

/// `environment`'s backend on `runner`, deployed with a module `tag` makes its own.
async fn environment(runner: &TestRunner, directory: &tempfile::TempDir, environment: &str, tag: &str) -> Backend {
    let store = SqliteStore::open(directory.path().join(format!("{environment}.db")), environment).unwrap();
    let backend = runner.backend_as(environment, store);
    backend.deploy(deployment(tag)).await.unwrap();
    backend
}

async fn count(backend: &Backend) -> i64 {
    serde_json::from_str(&backend.query(call("get", Value::Null)).await.unwrap().json).unwrap()
}

async fn bump(backend: &Backend, operation: String) -> i64 {
    serde_json::from_str(&backend.mutate(operation, call("bump", Value::Null)).await.unwrap().json).unwrap()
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
async fn a_busy_environment_leaves_another_room_to_run() {
    let mut config = config();
    config.instances = 8;
    config.instances_per_environment = 2;
    config.running = 2;
    let runner = TestRunner::with(config);
    let directory = tempfile::tempdir().unwrap();
    let noisy = environment(&runner, &directory, "noisy", "").await;
    let quiet = environment(&runner, &directory, "quiet", "").await;

    // The noisy environment's actions park on long effects, one more waiting for their slots, while busy loops hold
    // its query slots and every turn to run, starting again as each reaches its deadline.
    let mut parked = Vec::new();
    for _ in 0..3 {
        let id = noisy.allocate_action_id().await.unwrap();
        parked.push(noisy.start_action(id, call("park", json!(20_000))).await.unwrap());
    }
    let spinners: Vec<_> = (0..2)
        .map(|_| {
            let noisy = noisy.clone();
            tokio::spawn(async move {
                loop {
                    let _ = noisy.query(call("spin", Value::Null)).await;
                }
            })
        })
        .collect();
    eventually(|| runner.live() == 4).await;

    // Each mutation reads 50 rows, a call to its core for each.
    for n in 1..=10 {
        let started = Instant::now();
        let scanned = quiet.mutate(format!("scan-{n}"), call("scan", json!(50))).await.unwrap();
        assert_eq!(serde_json::from_str::<i64>(&scanned.json).unwrap(), n);
        assert_eq!(count(&quiet).await, n);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(1), "a mutation and a query took {elapsed:?}");
    }
    for spinner in spinners {
        spinner.abort();
    }
}

#[tokio::test]
async fn actions_cut_off_by_their_runner_finish_on_the_next_without_repeating_effects() {
    let mut runner = TestRunner::start();
    let directory = tempfile::tempdir().unwrap();
    let sleeper = environment(&runner, &directory, "sleeper", "").await;
    let grinder = environment(&runner, &directory, "grinder", "").await;

    let started = Instant::now();
    let id = sleeper.allocate_action_id().await.unwrap();
    let mut napping = sleeper.start_action(id, call("nap", json!(1_000))).await.unwrap();
    let id = grinder.allocate_action_id().await.unwrap();
    let mut grinding = grinder.start_action(id, call("grind", json!(10_000_000))).await.unwrap();
    // Each ran its first effect: one sleeps in its core, the other computes on the runner.
    while count(&sleeper).await == 0 || count(&grinder).await == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    eventually(|| runner.live() == 2).await;
    runner.restart();

    assert_eq!(&*napping.outcome().await.unwrap(), "2");
    assert_eq!(&*grinding.outcome().await.unwrap(), "2");
    assert!(started.elapsed() < chunk_contract::MAX_EXECUTION);
    for backend in [&sleeper, &grinder] {
        assert_eq!(bump(backend, "after".into()).await, 3);
    }
}

#[tokio::test]
async fn environments_whose_modules_evict_each_other_upload_them_again() {
    let mut config = config();
    // Room for one module: compiling either evicts the other.
    config.module_cache_bytes = 1;
    let runner = TestRunner::with(config);
    let directory = tempfile::tempdir().unwrap();
    let one = environment(&runner, &directory, "one", "one").await;
    let two = environment(&runner, &directory, "two", "two").await;

    for n in 1..=2 {
        for backend in [&one, &two] {
            assert_eq!(bump(backend, format!("bump-{n}")).await, n);
            assert_eq!(count(backend).await, n);
        }
    }
    for backend in [&one, &two] {
        let id = backend.allocate_action_id().await.unwrap();
        let outcome = backend.start_action(id, call("nap", json!(0))).await.unwrap().outcome().await.unwrap();
        assert_eq!(&*outcome, "4");
    }
}
