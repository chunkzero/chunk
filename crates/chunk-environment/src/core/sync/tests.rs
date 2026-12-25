mod claims;
mod commands;
mod effects;
mod hooks;
mod jvm;
mod jvm_effects;
mod jvm_methods;
mod moves;
mod network;
mod operator;
mod ownership;
mod runner;
mod runtime;
mod sends;
mod shutdown;

use super::*;
use chunk_contract::{Contracts, Deployment, Function, FunctionKind, RuntimeProfile, Schema, Visibility};
use chunk_proto::sync::v1::{
    Cursor, Entry, Update, call_response::Outcome, core_client::CoreClient, entry::State, error::Code,
};
use std::{io, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle};
use tonic::{Streaming, transport::Channel};

const JVM: &str = "jvm-credential-with-at-least-32-bytes-long";
/// Core's machine's private address.
const PRIVATE: std::net::IpAddr = std::net::IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
const SOURCE: &str = r"
export function get(ctx) { return ctx.db.get('counters', 'count')?.value ?? 0; }
export function add(ctx, by) { const value = get(ctx) + by; ctx.db.put('counters', 'count', {value}); return value; }
export function touch(ctx) { ctx.db.put('counters', 'other', {value: 1}); return 1; }
export function spin(ctx) { for (;;) {} }
export function boom(ctx) { throw 'x'.repeat(17 * 1024 * 1024); }
export function big(ctx) { return 'x'.repeat(900 * 1024) + get(ctx); }
export function bump(ctx, by) { return ctx.runMutation('add', by); }
export function slow(ctx, by) { ctx.runMutation('add', by); ctx.sleep(1000); return ctx.runMutation('add', by); }
export function nap(ctx, by) { ctx.sleep(1000); return by; }
export function whoami(ctx) { ctx.runMutation('add', 1); return JSON.stringify(ctx.caller); }
export function hidden(ctx) { return 0; }
export function fill(ctx, text) { return text; }
export function login(ctx) { return {allow: true, reason: JSON.stringify(ctx.caller)}; }
export function choices(ctx, {input}) { if (input === 'say spin') for (;;) {} return ['one', 'two']; }
export function permit(ctx) {
  const {kind, player, ...rest} = ctx.caller;
  return kind === 'gateway' && player === '00000000-0000-0000-0000-000000000001' && Object.keys(rest).length === 0;
}
export function say(ctx, {arguments: {text}}) {
  const method = {app: 'bridge', session: 'default', name: 'status'};
  if (text === 'enter') {
    ctx.platform({kind: 'enter', destination: {key: 'arena', session_type: 'bridge/default', machine_profile: 'small'}});
  } else if (text === 'cutover') {
    ctx.platform({kind: 'enter', destination: {key: 'arena', session_type: 'bridge/default', machine_profile: 'small'}});
    // An action may make only 256 calls, so polling faster could run out on a stalled machine.
    while (ctx.runQuery('get', null) === 0) ctx.sleep(200);
    ctx.platform({kind: 'message', text: 'followed'});
  } else if (text === 'status') {
    const status = ctx.platform({kind: 'session_call', method, arguments: {limit: 1}});
    if (status !== 7) throw new Error(`unexpected status ${status}`);
  } else if (text === 'wait') {
    ctx.sleep(300);
  } else if (text === 'hold') {
    ctx.sleep(1000);
  } else if (text === 'write') {
    ctx.sleep(300);
    ctx.runMutation('add', 1);
  } else if (text === 'queued') {
    ctx.platform({kind: 'session_call', method, arguments: {limit: 0}});
  } else if (text === 'sent') {
    const sent = ctx.platform({kind: 'session_send', method, arguments: {limit: 0, pad: 'x'.repeat(32 * 1024)}});
    if (sent.state !== 'accepted') throw new Error(`unexpected receipt ${JSON.stringify(sent)}`);
  } else if (text === 'big') {
    while (ctx.runQuery('get', null) === 0) ctx.sleep(200);
    throw new Error('x'.repeat(64 * 1024));
  } else if (text === 'pending') {
    ctx.platform({kind: 'message', text: '€'.repeat(4096)});
  } else {
    ctx.platform({kind: 'message', text});
  }
  return null;
}
export function follow(ctx, input) { return say(ctx, input); }
export function relocate(ctx, key) {
  const destination = {key, session_type: 'bridge/default', machine_profile: 'small'};
  const moved = ctx.platform({kind: 'move', player: '00000000-0000-0000-0000-000000000001', destination});
  return moved.state === 'accepted' ? moved.operationId : moved.reason;
}
";
const LOGIN: &str = "scopes/hooks/login";
const SAY: &str = "scopes/commands/say";
/// `say`, as a command whose effects follow its player to other sessions.
const FOLLOW: &str = "scopes/commands/follow";

fn deployment() -> Deployment {
    let suggestion = serde_json::json!({
        "type": "object", "fields": {"input": {"schema": {"type": "string"}}, "cursor": {"schema": {"type": "integer"}}}
    });
    let function = |kind, arguments| Function {
        kind,
        visibility: Visibility::Public,
        export: String::new(),
        arguments,
        result: Schema::Integer,
    };
    let functions = [
        ("get", function(FunctionKind::Query, Schema::Null)),
        ("add", function(FunctionKind::Mutation, Schema::Integer)),
        ("touch", function(FunctionKind::Mutation, Schema::Null)),
        ("spin", function(FunctionKind::Mutation, Schema::Null)),
        ("boom", function(FunctionKind::Query, Schema::Null)),
        ("big", Function { result: Schema::String, ..function(FunctionKind::Query, Schema::Null) }),
        ("bump", function(FunctionKind::Action, Schema::Integer)),
        ("slow", function(FunctionKind::Action, Schema::Integer)),
        ("nap", function(FunctionKind::Action, Schema::Integer)),
        ("whoami", Function { result: Schema::String, ..function(FunctionKind::Action, Schema::Null) }),
        ("hidden", Function { visibility: Visibility::Internal, ..function(FunctionKind::Action, Schema::Null) }),
        ("fill", Function { result: Schema::String, ..function(FunctionKind::Action, Schema::String) }),
        ("relocate", Function { result: Schema::String, ..function(FunctionKind::Action, Schema::String) }),
        (
            "choices",
            Function {
                visibility: Visibility::Internal,
                result: Schema::Array { items: Box::new(Schema::String) },
                ..function(FunctionKind::Query, serde_json::from_value(suggestion).unwrap())
            },
        ),
        (
            "permit",
            Function {
                visibility: Visibility::Internal,
                result: Schema::Boolean,
                ..function(FunctionKind::Query, Schema::Object { fields: std::collections::BTreeMap::new() })
            },
        ),
    ];
    let route = serde_json::json!(
        {"literals": [], "arguments": [{"name": "text", "parser": "word", "suggestions": {"query": "choices"}}]}
    );
    let domains = serde_json::json!({
        "version": 1, "scopes": {"": {"parent": null}}, "apps": {"bridge": ""},
        "hooks": {LOGIN: {"domain": "", "event": "player.login", "export": "login"}},
        "commands": {
            SAY: {
                "domain": "", "name": "say", "aliases": [], "export": "say", "permission": "permit",
                "follow_player": false, "routes": [route]
            },
            FOLLOW: {
                "domain": "", "name": "follow", "aliases": [], "export": "follow", "permission": "permit",
                "follow_player": true, "routes": [route]
            }
        }
    });
    Deployment {
        contracts: Contracts {
            domains: Some(serde_json::from_value(domains).unwrap()),
            session_methods: Some(serde_json::from_value(runtime::session_methods()).unwrap()),
            ..Contracts::default()
        },
        contract_version: chunk_contract::CONTRACT_VERSION,
        runtime_profile: RuntimeProfile::WasmV1,
        id: "test".into(),
        module: crate::tests::module(SOURCE),
        tables: serde_json::from_value(
            serde_json::json!({"counters": {"fields": {"value": {"schema": {"type": "integer"}}}}}),
        )
        .unwrap(),
        functions: functions
            .into_iter()
            .map(|(name, mut function)| {
                function.export = name.into();
                (name.into(), function)
            })
            .collect(),
    }
}

/// Runs no JVMs; its one process credential belongs to `host-1`.
struct Host;

#[tonic::async_trait]
impl chunk_control::Host for Host {
    async fn ensure(
        &self,
        _id: &str,
        _launch: &chunk_control::HostLaunch<'_>,
    ) -> chunk_control::Result<chunk_control::Progress> {
        Ok(chunk_control::Progress::Pending)
    }
    async fn release(&self, _id: &str) -> chunk_control::Result<bool> {
        Ok(true)
    }
    fn stopped(&self, _id: &str) -> bool {
        true
    }
    fn authenticate(&self, credential: &str) -> Option<String> {
        (credential == JVM).then(|| "host-1".into())
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    backend: Backend,
    stop: CancellationToken,
    /// Ends the services' open streams; the transport's shutdown cancels it too.
    streams: CancellationToken,
    task: JoinHandle<io::Result<()>>,
    control: Arc<Control>,
    /// Core's endpoint.
    endpoint: String,
    /// The network listener's endpoint, on loopback.
    network: String,
    client: CoreClient<Channel>,
    cli: String,
    /// The credential of gateway `proxy`, which holds the fake JVM's claims.
    gateway: String,
    liveness: Arc<Liveness>,
    /// The release archives core keeps.
    archives: Arc<super::super::Archives>,
    /// The AOT caches core keeps, under `aot` in `directory`.
    aot: Arc<super::super::AotCaches>,
}

/// Gateway `id`'s credential in environment `test`, whose control credential is `cli`.
fn gateway_credential(cli: &str, id: &str) -> String {
    Issuer::new("test", None, cli).machine(chunk_control::MachineKind::Gateway, id)
}

impl Fixture {
    async fn start() -> Self {
        Self::with_host(Arc::new(Host)).await
    }

    async fn with_host(host: Arc<dyn chunk_control::Host>) -> Self {
        Self::open(tempfile::tempdir().unwrap(), host).await
    }

    /// Starts core over the store in `directory`, which a stopped core may have left.
    async fn open(directory: tempfile::TempDir, host: Arc<dyn chunk_control::Host>) -> Self {
        Self::with_liveness(directory, host, Arc::default()).await
    }

    /// Starts core as [`Self::open`] does, following gateways with `liveness`.
    async fn with_liveness(
        directory: tempfile::TempDir,
        host: Arc<dyn chunk_control::Host>,
        liveness: Arc<Liveness>,
    ) -> Self {
        let store = chunk_store::SqliteStore::open(directory.path().join("environment.sqlite"), "test").unwrap();
        // Admits 24 live actions of the default heap, whatever the machine's memory.
        let budgets = chunk_backend::Budgets {
            actions: 24 * chunk_backend::ACTION_HEAP_BYTES,
            ..chunk_backend::Budgets::new(2 << 30)
        };
        let effects = chunk_backend::ActionEffects::new("test".into()).unwrap();
        let backend = Backend::with_budgets("test".into(), Box::new(store), effects, budgets).unwrap();
        backend.deploy(deployment()).await.unwrap();
        let (ready, started) = oneshot::channel();
        let stop = CancellationToken::new();
        let streams = CancellationToken::new();
        let archives = Arc::new(super::super::Archives::default());
        let aot = Arc::new(super::super::AotCaches::new(directory.path().join("aot"), None));
        let config = chunk_control::server::Config {
            state: directory.path().join("control"),
            system: backend.system(),
            connection: directory.path().join("control.json"),
            listener: tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap(),
            network: Some(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap()),
            control: chunk_control::Config { environment: "test".into(), defers_retirement: false },
            host,
            fresh: false,
            services: Some(Box::new({
                let streams = streams.clone();
                let inner = services(
                    backend.clone(),
                    liveness.clone(),
                    archives.clone(),
                    aot.clone(),
                    chunk_build::assets::Store::new(directory.path().join("assets")),
                    "test".into(),
                    Some("prod".into()),
                    None,
                    Some(PRIVATE),
                );
                move |control, token, transport, operations| {
                    let ending = streams.clone();
                    drop(tokio::spawn(async move {
                        transport.cancelled().await;
                        ending.cancel();
                    }));
                    inner(control, token, streams, operations)
                }
            })),
        };
        let task = tokio::spawn(chunk_control::server::run(config, ready, stop.clone()));
        let started = started.await.unwrap();
        let endpoint = started.connection.endpoint;
        let network = format!("http://{}", started.network.unwrap());
        let client = CoreClient::connect(endpoint.clone()).await.unwrap();
        let gateway = gateway_credential(&started.connection.token, "proxy");
        Self {
            directory,
            backend,
            stop,
            streams,
            task,
            control: started.control,
            endpoint,
            network,
            client,
            cli: started.connection.token,
            gateway,
            liveness,
            archives,
            aot,
        }
    }

    async fn call(&mut self, credential: &str, operation: &str, method: &str, arguments: &str) -> CallResponse {
        self.call_as(credential, operation, method, arguments, None).await
    }

    async fn call_as(
        &mut self,
        credential: &str,
        operation: &str,
        method: &str,
        arguments: &str,
        caller: Option<Caller>,
    ) -> CallResponse {
        let message = CallRequest {
            operation_id: operation.into(),
            method: method.into(),
            arguments: arguments.into(),
            deployment: "test".into(),
            caller,
            stream: String::new(),
        };
        self.client.call(authorized(message, credential)).await.unwrap().into_inner()
    }

    /// Reads the count as `credential`, naming `stream`.
    async fn call_on(&mut self, credential: &str, stream: &str) -> CallResponse {
        let message = CallRequest {
            method: "get".into(),
            arguments: "null".into(),
            deployment: "test".into(),
            stream: stream.into(),
            ..CallRequest::default()
        };
        self.client.call(authorized(message, credential)).await.unwrap().into_inner()
    }

    async fn stop(self) {
        self.close().await;
    }

    /// Stops core and starts it again over the same store with `host`, as after a restart.
    async fn restart(self, host: Arc<dyn chunk_control::Host>) -> Self {
        let control = self.control.clone();
        let directory = self.close().await;
        // Streams still ending hold control, and with it the store the restart reopens.
        let ended = async {
            while Arc::strong_count(&control) > 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), ended).await.expect("core's streams ended");
        tokio::task::spawn_blocking(move || drop(control)).await.unwrap();
        Self::open(directory, host).await
    }

    /// Stops core, returning the directory of its store.
    async fn close(self) -> tempfile::TempDir {
        self.stop.cancel();
        self.task.await.unwrap().unwrap();
        let backend = self.backend;
        tokio::task::spawn_blocking(move || drop(backend)).await.unwrap();
        self.directory
    }
}

fn authorized<T>(message: T, credential: &str) -> Request<T> {
    let mut request = Request::new(message);
    if !credential.is_empty() {
        request.metadata_mut().insert("authorization", format!("Bearer {credential}").parse().unwrap());
    }
    request
}

fn code(response: &CallResponse) -> Code {
    match &response.outcome {
        Some(Outcome::Error(error)) => error.code(),
        outcome => panic!("expected an error, got {outcome:?}"),
    }
}

fn revision(position: Option<&Position>) -> u64 {
    position.expect("a position").revision
}

/// A subscription to `gateway/<id>` as gateway process `instance`.
fn gateway_topic(id: &str, instance: &str) -> SubscribeRequest {
    let arguments = chunk_proto::sync::v1::GatewayArguments { instance: instance.into() }.encode_to_vec();
    SubscribeRequest { topic: format!("gateway/{id}"), arguments, ..SubscribeRequest::default() }
}

async fn next(updates: &mut Streaming<Update>) -> Update {
    let update = tokio::time::timeout(Duration::from_secs(10), updates.message()).await.unwrap().unwrap();
    update.expect("an update")
}

/// Reads position-only updates until one reaches `target`'s position, failing at `deadline`.
async fn advance(updates: &mut Streaming<Update>, target: &CallResponse, deadline: tokio::time::Instant) {
    loop {
        let update = tokio::time::timeout_at(deadline, updates.message()).await.expect("an advance in time");
        let update = update.unwrap().expect("an update");
        assert!(update.upserts.is_empty() && update.removed.is_empty() && !update.snapshot);
        if revision(update.position.as_ref()) >= revision(target.position.as_ref()) {
            return;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retried_mutations_return_their_committed_outcome() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    let first = fixture.call(&cli, "add-once", "add", "2").await;
    assert_eq!(first.outcome, Some(Outcome::Result(b"2".to_vec())));
    assert!(first.position.is_some());
    assert_eq!(fixture.call(&cli, "add-once", "add", "2").await, first);
    assert_eq!(code(&fixture.call(&cli, "add-once", "add", "3").await), Code::OperationMismatch);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_credentials_and_foreign_sessions_are_refused() {
    let mut fixture = Fixture::start().await;
    for credential in ["", "not-a-credential"] {
        let message = CallRequest { method: "get".into(), deployment: "test".into(), ..CallRequest::default() };
        let status = fixture.client.call(authorized(message, credential)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }
    let caller = Caller { session: "elsewhere".into(), player: String::new() };
    assert_eq!(code(&fixture.call_as(JVM, "", "get", "null", Some(caller)).await), Code::Denied);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn query_streams_follow_mutations_and_advance_past_unrelated_ones() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"count": {"function": "get"}}"#.to_vec(),
        deployment: "test".into(),
        ..SubscribeRequest::default()
    };
    let mut updates = fixture.client.subscribe(authorized(subscription, &cli)).await.unwrap().into_inner();
    let entry = |value: &'static str| Entry { key: "count".into(), state: Some(State::Value(value.into())) };
    let snapshot = next(&mut updates).await;
    assert!(snapshot.snapshot && !snapshot.stream.is_empty());
    assert_eq!(snapshot.upserts, [entry("0")]);
    // Idle streams advance at most once a second; this one catches up to its own credential's writes sooner.
    let prompt = tokio::time::Instant::now() + Duration::from_millis(900);

    let added = fixture.call(&cli, "add", "add", "5").await;
    let mut update = next(&mut updates).await;
    while update.upserts.is_empty() {
        update = next(&mut updates).await;
    }
    assert_eq!(update.upserts, [entry("5")]);
    assert!(revision(update.position.as_ref()) >= revision(added.position.as_ref()));

    let touched = fixture.call(&cli, "touch", "touch", "null").await;
    advance(&mut updates, &touched, prompt).await;

    // Another credential's write waits for the next idle advance.
    let gateway = fixture.gateway.clone();
    let written = fixture.call(&gateway, "gateway-touch", "touch", "null").await;
    let quiet = tokio::time::timeout(Duration::from_millis(500), updates.message()).await;
    assert!(quiet.is_err(), "the idle stream advanced promptly");
    advance(&mut updates, &written, tokio::time::Instant::now() + Duration::from_secs(1)).await;
    drop(updates);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_errors_stay_in_band() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    let bounded = |error: &Error| {
        assert_eq!(error.code(), Code::Application);
        assert!(error.message.len() < 65 * 1024 && error.message.ends_with("(truncated)"));
    };
    match &fixture.call(&cli, "", "boom", "null").await.outcome {
        Some(Outcome::Error(error)) => bounded(error),
        outcome => panic!("expected an error, got {outcome:?}"),
    }

    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"boom": {"function": "boom"}, "count": {"function": "get"}}"#.to_vec(),
        deployment: "test".into(),
        ..SubscribeRequest::default()
    };
    let mut updates = fixture.client.subscribe(authorized(subscription, &cli)).await.unwrap().into_inner();
    let snapshot = next(&mut updates).await;
    match &snapshot.upserts[0] {
        Entry { key, state: Some(State::Error(error)) } if key == "boom" => bounded(error),
        entry => panic!("expected an error entry, got {:?}", entry.key),
    }
    fixture.call(&cli, "add", "add", "5").await;
    let mut update = next(&mut updates).await;
    while update.upserts.is_empty() {
        update = next(&mut updates).await;
    }
    assert_eq!(update.upserts, [Entry { key: "count".into(), state: Some(State::Value("5".into())) }]);
    drop(updates);
    fixture.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_whose_client_stopped_reading_releases_its_subscription_and_ends_with_its_error() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"big": {"function": "big"}}"#.to_vec(),
        deployment: "test".into(),
        ..SubscribeRequest::default()
    };
    let mut updates = fixture.client.subscribe(authorized(subscription, &cli)).await.unwrap().into_inner();
    // Each value is most of a mebibyte, and each has time to be sent, so these fill every buffer up to the client.
    for count in 0..16 {
        fixture.call(&cli, &format!("add-{count}"), "add", "1").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // A position-only advance while the client is full.
    fixture.call(&cli, "touch", "touch", "null").await;

    // The transport keeps running, so the client reads the stream to its end before the server closes any connection.
    fixture.streams.cancel();
    let deployment = chunk_backend::DeploymentId::new("test").unwrap();
    let released = async {
        while fixture.backend.release(deployment.clone()).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(2), released).await.expect("the subscription released promptly");
    let mut last = next(&mut updates).await;
    while let Some(update) = tokio::time::timeout(Duration::from_secs(10), updates.message()).await.unwrap().unwrap() {
        last = update;
    }
    assert_eq!(last.error.map(|error| error.code()), Some(Code::Unavailable));
    drop(updates);
    fixture.stop().await;
}

#[tokio::test]
async fn core_stops_within_its_grace_while_a_client_never_reads() {
    let mut fixture = Fixture::start().await;
    let cli = fixture.cli.clone();
    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"big": {"function": "big"}}"#.to_vec(),
        deployment: "test".into(),
        ..SubscribeRequest::default()
    };
    let mut updates = fixture.client.subscribe(authorized(subscription, &cli)).await.unwrap().into_inner();
    for count in 0..16 {
        fixture.call(&cli, &format!("add-{count}"), "add", "1").await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    tokio::time::pause();
    let stopping = tokio::time::Instant::now();
    fixture.stop().await;
    assert!(stopping.elapsed() < chunk_service::GRACE + Duration::from_secs(1));
    tokio::time::resume();
    // The connection was closed rather than drained, so the stream breaks off without its final update.
    let ended = loop {
        match updates.message().await {
            Ok(Some(_)) => {}
            ended => break ended,
        }
    };
    assert!(ended.is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_player_stream_ends_once_the_player_moves_to_another_session() {
    use chunk_control::MoveRequest;
    use chunk_proto::sync::v1::ClaimPhase;
    let (mut fixture, jvm) = runtime::with_jvm().await;
    let control = fixture.control.clone();
    let assignment = control.claim(runtime::login()).await.unwrap();
    let session = assignment.delivery.and_then(|delivery| delivery.session).unwrap().id;
    control.activate(assignment.claim.unwrap()).await.unwrap();
    // The JVM reports the arrival on its own stream.
    while !runtime::players(&control).iter().any(|player| player.phase() == ClaimPhase::Arrived) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"count": {"function": "get"}}"#.to_vec(),
        deployment: "test".into(),
        caller: Some(Caller { session, player: runtime::PLAYER.into() }),
        ..SubscribeRequest::default()
    };
    let mut updates = fixture.client.subscribe(authorized(subscription, JVM)).await.unwrap().into_inner();
    assert!(next(&mut updates).await.snapshot);

    let request = MoveRequest {
        operation_id: "move".into(),
        player_id: runtime::PLAYER.into(),
        demand: runtime::demand("arena"),
        source: None,
    };
    let moved = control.claim(control.move_player(request).unwrap()).await.unwrap();
    // Control's change feed ends the stream at once, not at its next idle advance.
    let prompt = tokio::time::Instant::now() + Duration::from_millis(500);
    control.cancel(runtime::login()).await.unwrap();
    control.activate(moved.claim.unwrap()).await.unwrap();
    let update = tokio::time::timeout_at(prompt, updates.message()).await.expect("a prompt end");
    let update = update.unwrap().expect("an update");
    assert_eq!(update.error.map(|error| error.code()), Some(Code::Denied));
    assert!(updates.message().await.unwrap().is_none());
    drop(updates);
    fixture.stop().await;
    jvm.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_acts_only_for_players_it_holds_claims_for() {
    let (mut fixture, jvm) = runtime::with_jvm().await;
    fixture.control.claim(runtime::login()).await.unwrap();
    let holder = fixture.gateway.clone();
    let other = gateway_credential(&fixture.cli, "other");
    let player = || Some(Caller { session: String::new(), player: runtime::PLAYER.into() });

    let held = fixture.call_as(&holder, "", "get", "null", player()).await;
    assert_eq!(held.outcome, Some(Outcome::Result(b"0".to_vec())));
    assert_eq!(code(&fixture.call_as(&other, "", "get", "null", player()).await), Code::Denied);

    let subscription = SubscribeRequest {
        topic: "queries".into(),
        arguments: br#"{"count": {"function": "get"}}"#.to_vec(),
        deployment: "test".into(),
        caller: player(),
        ..SubscribeRequest::default()
    };
    let mut held = fixture.client.subscribe(authorized(subscription.clone(), &holder)).await.unwrap().into_inner();
    assert!(next(&mut held).await.snapshot);
    let mut foreign = fixture.client.subscribe(authorized(subscription, &other)).await.unwrap().into_inner();
    assert_eq!(next(&mut foreign).await.error.map(|error| error.code()), Some(Code::Denied));
    drop((held, foreign));
    fixture.stop().await;
    jvm.abort();
}
