use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use chunk_build::scriptc::{Toolchain, compile};
use chunk_contract::{
    Contracts, Deployment, EnvManifest, Field, Function, FunctionKind, RuntimeProfile, Schema, Visibility,
};
use chunk_js::{ActionHost, ActionInvocation, Cancellation, DeploymentId, HostFuture, Json, Limits, Mode};
use chunk_store::{DocumentKey, Revision, SqliteStore, Storage, Write};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::{Code, Engine};
use crate::{
    ActionEffects, Backend, Call,
    evaluate::{Target, evaluate},
    reads::View,
};

/// `fixture/server/main.ts` compiled by scriptc, or `None` where its toolchain isn't cached.
fn guest() -> Option<&'static [u8]> {
    static GUEST: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    let guest = GUEST.get_or_init(|| {
        let Ok(Some(toolchain)) = Toolchain::cached() else { return None };
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/engine/fixture");
        Some(compile(&toolchain, &fixture, Path::new("server/main.ts")).unwrap())
    });
    if guest.is_none() {
        eprintln!(
            "skipped: scriptc isn't cached for this host; run `cargo test -p chunk-build scriptc -- --ignored` once to \
             download it"
        );
    }
    guest.as_deref()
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
        source: STANDARD.encode(wasm),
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
    let Some(wasm) = guest() else { return };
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
    engine.register(id, &Code::of(&deployment, &mut None).unwrap(), Limits::default(), Json::empty()).unwrap();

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
    let Some(wasm) = guest() else { return };
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;
    assert_eq!(&*backend.mutate("first".into(), call("increment", Value::Null)).await.unwrap().json, "1");
    assert_eq!(&*backend.mutate("second".into(), call("increment", Value::Null)).await.unwrap().json, "2");
    assert_eq!(text(&backend.query(call("count", Value::Null)).await.unwrap().json), "2/1");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_action_runs_a_mutation_and_fetches() {
    let Some(wasm) = guest() else { return };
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
    let Some(wasm) = guest() else { return };
    let code = Code::of(&deployment(wasm), &mut None).unwrap();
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

    let result =
        super::action(&DeploymentId::new("wasm").unwrap(), &code, invocation, Arc::new(Idle), &Cancellation::default());

    assert!(matches!(result, Err(chunk_js::Error::Deadline)), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queries_see_variables_and_actions_also_see_secrets() {
    let Some(wasm) = guest() else { return };
    let directory = tempfile::tempdir().unwrap();
    let backend = backend(&directory, wasm).await;
    let query = backend.query(call("env", Value::Null)).await.unwrap();
    assert_eq!(text(&query.json), r#"{"GREETING":"hello"} [] null"#);
    let action = act(&backend, call("secretEnv", Value::Null)).await.unwrap();
    assert_eq!(text(&action), r#"{"GREETING":"hello"} ["TOKEN"] "s3cret""#);
}
