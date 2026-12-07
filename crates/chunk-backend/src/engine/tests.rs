use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use chunk_contract::{
    Contracts, Deployment, EnvManifest, Field, Function, FunctionKind, RuntimeProfile, Schema, Visibility,
};
use chunk_store::{DocumentKey, Revision, SqliteStore, Storage, Write};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::{
    Engine, Loader,
    guest::{Capabilities, Guest, State},
    transaction::{Profile, Transaction},
};
use crate::engine::{
    ActionHost, ActionInvocation, Cancellation, DeploymentId, HostFuture, Json, Key, Limits, Mode, ReadHost,
};
use crate::{
    ActionEffects, Backend, Call,
    evaluate::{Target, evaluate},
    reads::View,
};
use chunk_wasm::{Clock, Host as _, HostError};

const SOURCE: &str = r"
function counter(ctx) { return ctx.db.get('counters', 'a')?.value ?? 0; }
export function count(ctx) { return counter(ctx) + '/' + ctx.db.scan('counters').length; }
export function increment(ctx) { const value = counter(ctx) + 1; ctx.db.put('counters', 'a', {value}); return value; }
export function bump(ctx, {url}) {
  const count = ctx.runMutation('increment', null);
  const outcome = ctx.fetch({url});
  return count + ' ' + outcome.state + ' ' + outcome.body;
}
export function nap(ctx) { ctx.sleep(10000); return null; }
export function env(ctx) { return JSON.stringify(ctx.env); }
export function secretEnv(ctx) { return ctx.env.GREETING + ' ' + ctx.env.TOKEN; }
";

const STARTUP: &str = r"
const born = Date.now();
export function startup() { return JSON.stringify({born, now: Date.now()}); }
";

fn wasm() -> Vec<u8> {
    crate::tests::module(SOURCE)
}

fn deployment(wasm: &[u8]) -> Deployment {
    let url = Schema::Object { fields: [("url".into(), Field { schema: Schema::String, optional: false })].into() };
    let functions = [
        ("count", FunctionKind::Query, Schema::Null, Schema::String),
        ("increment", FunctionKind::Mutation, Schema::Null, Schema::Integer),
        ("bump", FunctionKind::Action, url, Schema::String),
        ("nap", FunctionKind::Action, Schema::Null, Schema::Null),
        ("env", FunctionKind::Query, Schema::Null, Schema::String),
        ("secretEnv", FunctionKind::Action, Schema::Null, Schema::String),
        ("startup", FunctionKind::Query, Schema::Null, Schema::String),
    ];
    let env = EnvManifest {
        vars: [("GREETING".into(), "hello".into())].into(),
        secrets: ["TOKEN".into()].into(),
        ..EnvManifest::default()
    };
    Deployment {
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: RuntimeProfile::WasmV1,
        id: "wasm".into(),
        module: wasm.to_vec(),
        tables: serde_json::from_value(json!({"counters": {"fields": {"value": {"schema": {"type": "integer"}}}}}))
            .unwrap(),
        functions: functions
            .into_iter()
            .map(|(name, kind, arguments, result)| {
                let function =
                    Function { kind, visibility: Visibility::Public, export: name.into(), arguments, result };
                (name.into(), function)
            })
            .collect(),
        contracts: Contracts { env, ..Contracts::default() },
    }
}

fn call(function: &str, arguments: Value) -> Call {
    Call {
        deployment: DeploymentId::new("wasm").unwrap(),
        function: function.into(),
        arguments: arguments.into(),
        caller: json!({"player": "alice"}).into(),
    }
}

/// A backend serving the fixture, whose actions read secret `TOKEN` and may fetch from loopback addresses.
async fn backend(directory: &tempfile::TempDir, wasm: &[u8]) -> Backend {
    let secrets = [("TOKEN".to_owned(), "s3cret".to_owned())].into_iter().collect();
    let effects = ActionEffects::new("test".into()).unwrap().with_policy(|ip| ip.is_loopback()).with_secrets(secrets);
    let store = SqliteStore::open(directory.path().join("wasm.db"), "test").unwrap();
    let backend = Backend::with_action_effects("test".into(), Box::new(store), effects).unwrap();
    backend.deploy(deployment(wasm)).await.unwrap();
    backend
}

async fn act(backend: &Backend, call: Call) -> crate::Result<Arc<str>> {
    backend.start_action(backend.allocate_action_id().await.unwrap(), call).await.unwrap().outcome().await
}

fn text(json: &str) -> String {
    serde_json::from_str(json).unwrap()
}

#[test]
fn a_query_reads_its_snapshot_and_records_its_read_set() {
    let wasm = &wasm();
    let directory = tempfile::tempdir().unwrap();
    let mut store = SqliteStore::open(directory.path().join("reads.db"), "test").unwrap();
    let deployment = deployment(wasm);
    store.apply_schema(&deployment.tables).unwrap();
    let mut view = View::new(store.snapshot().unwrap());
    let document = |id: &str, value| Write { key: DocumentKey::new("counters", id).unwrap(), value: Some(value) };
    view.apply(
        Revision(view.revision.0 + 1),
        &[document("a", json!({"value": 2})), document("b", json!({"value": 5}))],
    );
    let mut engine = Engine::new().unwrap();
    let id = DeploymentId::new("wasm").unwrap();
    engine
        .register(id, &Loader::Local(None).load(&deployment.module, true).unwrap(), Limits::default(), Json::empty())
        .unwrap();

    let call = call("count", Value::Null);
    let target =
        Target { call: &call, function: None, contract: None, secrets: &crate::effects::SecretSlot::default() };
    let (execution, reads) = evaluate(&mut engine, target, Mode::Query, Arc::new(view), &Cancellation::default(), None);

    assert_eq!(execution.unwrap().value, r#""2/2""#);
    assert_eq!(reads.points.into_iter().collect::<Vec<_>>(), [DocumentKey::new("counters", "a").unwrap()]);
    assert!(
        matches!(&reads.ranges[..], [range] if range.table == "counters" && range.start.is_none() && range.end.is_none())
    );
    assert!(!reads.caller && !reads.time);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mutation_commits_its_writes() {
    let wasm = &wasm();
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;
    assert_eq!(&*backend.mutate("first".into(), call("increment", Value::Null)).await.unwrap().json, "1");
    assert_eq!(&*backend.mutate("second".into(), call("increment", Value::Null)).await.unwrap().json, "2");
    assert_eq!(text(&backend.query(call("count", Value::Null)).await.unwrap().json), "2/1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_runs_a_mutation_and_fetches() {
    let wasm = &wasm();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            stream.read_exact(&mut byte).await.unwrap();
            request.push(byte[0]);
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ndone").await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;

    let outcome = act(&backend, call("bump", json!({"url": url}))).await.unwrap();

    assert_eq!(text(&outcome), "1 completed done");
    assert_eq!(text(&backend.query(call("count", Value::Null)).await.unwrap().json), "1/1");
    server.await.unwrap();
}

#[test]
fn a_deadline_ends_an_action_parked_on_its_host() {
    struct Idle;
    impl ActionHost for Idle {
        fn call(&self, _: u32, _: Mode, _: String, _: Json) -> HostFuture<String> {
            Box::pin(std::future::pending())
        }
    }
    let wasm = &wasm();
    let code = Loader::Local(None).load(wasm, true).unwrap();
    let started = Instant::now();
    let invocation = ActionInvocation {
        id: "nap".into(),
        export: "nap".into(),
        arguments: Value::Null.into(),
        caller: Value::Null.into(),
        timestamp: 0,
        seed: 0,
        deadline: started + Duration::from_millis(200),
        env: Json::empty(),
    };

    let result = super::action(&code, invocation, Arc::new(Idle), &Cancellation::default());

    assert!(matches!(result, Err(crate::engine::ExecutionError::Deadline)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn a_guest_repeating_a_large_reply_fails_on_a_runner_instead_of_filling_core() {
    // Asks for `env` a hundred times and keeps nothing; none of those replies is charged to an effect or read budget.
    let guest = wat::parse_str(
        r#"(module
            (import "chunk" "call" (func $call (param i32 i32 i32 i32 i32 i32) (result f64)))
            (import "chunk" "read" (func $read (param i32 i32) (result f64)))
            (memory (export "memory") 32)
            (data (i32.const 0) "env")
            (func (export "chunk_invoke") (result f64)
                (local $i i32)
                (drop (call $read (i32.const 1024) (i32.const 1024)))
                (drop (call $read (i32.const 1024) (i32.const 1024)))
                (loop $again
                    (drop (call $call (i32.const 0) (i32.const 3) (i32.const 16) (i32.const 0)
                        (i32.const 1024) (i32.const 1500000)))
                    (local.set $i (i32.add (local.get $i) (i32.const 1)))
                    (br_if $again (i32.lt_u (local.get $i) (i32.const 100))))
                (f64.const 0)))"#,
    )
    .unwrap();
    struct Idle;
    impl ActionHost for Idle {
        fn call(&self, _: u32, _: Mode, _: String, _: Json) -> HostFuture<String> {
            Box::pin(std::future::pending())
        }
    }
    let runner = crate::tests::remote::TestRunner::start();
    let code = Loader::new(&runner.executor()).unwrap().load(&guest, true).unwrap();
    let invocation = ActionInvocation {
        id: "hog".into(),
        export: "hog".into(),
        arguments: Value::Null.into(),
        caller: Value::Null.into(),
        timestamp: 0,
        seed: 0,
        deadline: Instant::now() + Duration::from_secs(20),
        env: json!({"BIG": "x".repeat(900_000)}).into(),
    };

    let result = super::action(&code, invocation, Arc::new(Idle), &Cancellation::default());

    assert!(matches!(result, Err(crate::engine::ExecutionError::Heap)), "{result:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queries_see_variables_and_actions_also_see_secrets() {
    let wasm = &wasm();
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;
    let query = backend.query(call("env", Value::Null)).await.unwrap();
    assert_eq!(text(&query.json), r#"{"GREETING":"hello"}"#);
    let action = act(&backend, call("secretEnv", Value::Null)).await.unwrap();
    assert_eq!(text(&action), "hello s3cret");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn top_level_code_sees_the_clock_at_zero_and_handlers_see_the_invocations() {
    let wasm = &crate::tests::module(STARTUP);
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;
    let query = backend.query(call("startup", Value::Null)).await.unwrap();
    let seen: Value = serde_json::from_str(&text(&query.json)).unwrap();
    assert_eq!(seen["born"], 0);
    assert!(seen["now"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn a_guest_reaches_only_log_until_its_module_has_started() {
    struct NoReads;
    impl ReadHost for NoReads {
        fn get(&mut self, _: &Key) -> Result<Option<Value>, String> {
            Err("no reads".into())
        }

        fn scan(&mut self, _: &str, _: Option<&str>, _: Option<&str>) -> Result<Vec<(String, Value)>, String> {
            Err("no reads".into())
        }
    }
    let state = State {
        started: false,
        profile: Profile::new(5000, 7).unwrap(),
        caller: Json::empty(),
        env: Json::empty(),
        capabilities: Capabilities::Transaction(Transaction::new(
            Box::new(NoReads),
            Mode::Query,
            Cancellation::default(),
        )),
    };
    let mut guest = Guest(Arc::new(Mutex::new(state)));
    let refused = guest.call("env", b"null", 1024).await.unwrap_err();
    assert!(matches!(refused, HostError::Reject(body) if body.starts_with(br#"{"name":"Error""#)));
    assert!(guest.call("log", br#"{"level":"info","message":"hi"}"#, 1024).await.is_ok());
    assert_eq!(guest.time(Clock::Realtime), 0);
    let mut bytes = [0; 8];
    assert!(guest.random(&mut bytes).is_err());

    guest.started();
    assert!(guest.call("env", b"null", 1024).await.is_ok());
    assert_eq!(guest.time(Clock::Realtime), 5_000_000_000);
    guest.random(&mut bytes).unwrap();
    assert_ne!(bytes, [0; 8]);
}
