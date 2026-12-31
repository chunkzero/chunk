use super::*;
use chunk_contract::ControlConnection;
use chunk_proto::sync::v1::{
    CallRequest, GatewayArguments, JvmRegistration, SubscribeRequest, core_client::CoreClient,
};
use prost::Message;
use std::{net::SocketAddr, path::Path};

/// A subscription to `gateway/<id>` as a gateway process.
fn gateway_topic(id: &str) -> SubscribeRequest {
    let arguments = GatewayArguments { instance: "test".into() }.encode_to_vec();
    SubscribeRequest { topic: format!("gateway/{id}"), arguments, ..SubscribeRequest::default() }
}

/// `source`, JavaScript whose exports take the raw context of their kind and their arguments, as a module. Modules are
/// cached by source beside scriptc.
pub(crate) fn module(source: &str) -> Vec<u8> {
    // Compiling blocks on a runtime of its own, so it runs off the caller's.
    std::thread::scope(|scope| scope.spawn(|| chunk_build::compile_script(source).unwrap()).join().unwrap())
}

/// A deployment whose `status` query answers with `motd`.
fn bundle(id: &str, motd: &str) -> chunk_contract::Deployment {
    let string = serde_json::json!({"schema": {"type": "string"}});
    let integer = serde_json::json!({"schema": {"type": "integer"}});
    let mut deployment: chunk_contract::Deployment = serde_json::from_value(serde_json::json!({
        "contract_version": 3, "id": id, "tables": {},
        "functions": {"status": {
            "kind": "query", "visibility": "public", "export": "status",
            "arguments": {"type": "object", "fields": {"host": string}},
            "result": {"type": "object", "fields": {"motd": string, "online": integer, "max": integer}}
        }}
    }))
    .unwrap();
    deployment.module =
        module(&format!("export function status() {{ return {{motd: {motd:?}, online: 0, max: 8}}; }}"));
    deployment
}

fn core_config(directory: &Path) -> CoreConfig {
    let path = directory.join("bundle.json");
    let bundle = bundle("test", "Serving test");
    std::fs::write(&path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    std::fs::write(directory.join("backend.wasm"), &bundle.module).unwrap();
    let state = directory.join("state");
    CoreConfig {
        bundle: Some(path),
        environment: "test".into(),
        environment_name: None,
        secrets: chunk_backend::Secrets::default(),
        control_record: state.join("control.json"),
        assets: state.join("assets"),
        state,
        control_bind: "127.0.0.1:0".parse().unwrap(),
        core_bind: None,
        private_address: None,
        java: "java".into(),
        environment_token: None,
        fresh: false,
        defers_retirement: false,
        replication: None,
        fork: None,
        executor: chunk_backend::Executor::InProcess,
        limits: crate::CoreLimits::default(),
    }
}

/// Core runs the crons of the release control makes current, and moves on with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crons_follow_the_current_release() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(core_config(directory.path()), || {}).await.unwrap();
    let backend = core.backend().unwrap();
    for (id, minutes) in [("first", 600), ("second", 1200)] {
        let mut deployment = bundle(id, "Crons");
        let function = serde_json::json!({
            "kind": "action", "visibility": "internal", "export": "cron_tick",
            "arguments": {"type": "object", "fields": {}}, "result": {"type": "null"}
        });
        deployment.functions.insert("crons/tick".into(), serde_json::from_value(function).unwrap());
        deployment.contracts.crons = [("tick".into(), chunk_contract::CronSchedule::Minutes(minutes))].into();
        core.deploy(deployment).await.unwrap();
        core.activate(release(id), chunk_control::DrainPolicy::default()).unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            let caller = || serde_json::json!({"kind": "cron"}).into();
            while backend.job("cron/tick".into(), caller()).await.map_or(true, |job| job.deployment != id) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert!(backend.wake_handoff().await.unwrap().due_at.is_some());
    }
    drop(backend);
    core.stop(|| {}).await.unwrap();
}

/// Release `id` of the test environment.
fn release(id: &str) -> chunk_control::Release {
    serde_json::from_value(serde_json::json!({
        "apps": {"lobby": {"id": "lobby", "jar": "lobby.jar", "sha256": "digest", "java_version": 25,
            "sessions": {"default": {"machine_profile": "small", "capacity": 8}}}},
        "deployment": {"environment": "test", "deployment": id}, "release_id": id,
        "profiles": {"small": {"memory_mib": 512, "max_sessions": 2}},
        "session_types": {"lobby/default": {"app": "lobby", "machine_profile": "small", "capacity": 8}},
        "max_processes": 1, "idle_node_timeout_seconds": 0
    }))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_gateway_answers_http_with_the_current_releases_routes() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(core_config(directory.path()), || {}).await.unwrap();
    let string = serde_json::json!({"schema": {"type": "string"}});
    let pairs = serde_json::json!({"schema": {"type": "array", "items":
        {"type": "object", "fields": {"name": string, "value": string}}}});
    let deploy = async |id: &str| {
        let mut deployment = bundle(id, "HTTP");
        let function = serde_json::json!({
            "kind": "action", "visibility": "internal", "export": "http_echo",
            "arguments": {"type": "object", "fields": {
                "method": string, "path": string, "params": pairs, "query": pairs, "headers": pairs, "body": string}},
            "result": {"type": "object", "fields": {
                "status": {"schema": {"type": "integer"}}, "headers": pairs, "body": string}},
        });
        deployment.functions.insert("http/echo".into(), serde_json::from_value(function).unwrap());
        let route = serde_json::json!({"echo": {"method": "POST", "path": "/echo/:name"}});
        deployment.contracts.http = serde_json::from_value(route).unwrap();
        deployment.module = module(&format!(
            "export function http_echo(ctx, request) {{
                if (request.body === 'throw') throw new Error('secret detail');
                const custom = request.headers.find((header) => header.name === 'x-custom').value;
                const headers = [{{name: 'x-release', value: {id:?}}}, {{name: 'content-length', value: '1'}}];
                const body = [ctx.caller.kind, request.params[0].value, request.query[0].value, custom, request.body];
                return {{status: 201, headers, body: body.join('|')}};
            }}"
        ));
        core.deploy(deployment).await.unwrap();
        core.activate(release(id), chunk_control::DrainPolicy::default()).unwrap();
    };
    deploy("first").await;
    let gateway = LocalGateway::start(core.route().unwrap()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let url = |path: &str| format!("http://{}{path}", gateway.http);
    let echo = async |body: String| {
        let request = client.post(url("/echo/a%20b?q=c%26d")).header("x-custom", "1").header("x-custom", "2");
        let response = request.body(body).send().await.unwrap();
        let release = response.headers().get("x-release").map(|release| release.to_str().unwrap().to_owned());
        (response.status().as_u16(), release, response.text().await.unwrap())
    };
    assert_eq!(echo("hé".into()).await, (201, Some("first".into()), "http|a b|c&d|1, 2|hé".into()));
    deploy("second").await;
    assert_eq!(echo("x".into()).await.1.as_deref(), Some("second"));

    assert_eq!(echo("throw".into()).await, (500, None, r#"{"error":"Internal error"}"#.into()));
    assert_eq!(echo("x".repeat(128 * 1024 + 1)).await.0, 413);
    assert_eq!(client.get(url("/other")).send().await.unwrap().status(), 404);
    let refused = client.get(url("/echo/a")).send().await.unwrap();
    assert_eq!((refused.status().as_u16(), &refused.headers()["allow"]), (405, &"POST".parse().unwrap()));
    gateway.stop().await;
    core.stop(|| {}).await.unwrap();
}

/// A gateway on a loopback port that sends every player on `route`, as `chunk dev` runs one.
pub(crate) struct LocalGateway {
    pub address: SocketAddr,
    pub http: SocketAddr,
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl LocalGateway {
    pub(crate) async fn start(route: chunk_proxy::Route) -> Self {
        let routes = chunk_proxy::StaticRoutes::new(chunk_proxy::RouteTable::any(route));
        let loopback = "127.0.0.1:0".parse().unwrap();
        let config = chunk_proxy::Config {
            routes: std::sync::Arc::new(routes),
            http_bind: Some(loopback),
            ..Default::default()
        };
        let proxy = chunk_proxy::Proxy::bind(loopback, config).await.unwrap();
        let address = proxy.local_addr().unwrap();
        let http = proxy.http_addr().unwrap().unwrap();
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(proxy.run(async move {
            shutdown.cancelled().await;
            Ok(())
        }));
        Self { address, http, stop, task }
    }

    pub(crate) async fn stop(self) {
        self.stop.cancel();
        self.task.await.unwrap().unwrap();
    }
}

fn authorized<T>(message: T, token: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
    request
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_binds_its_network_listener_only_when_configured_and_derives_stable_gateway_credentials() {
    for bind in [None, Some("127.0.0.1:0".parse().unwrap())] {
        let directory = tempfile::tempdir().unwrap();
        let mut config = core_config(directory.path());
        config.core_bind = bind;
        let core = Core::start(config, || {}).await.unwrap();
        assert_eq!(core.network_address().is_some(), bind.is_some());
        let credential = core.gateway_credential("remote").unwrap();
        assert_eq!(core.gateway_credential("remote").unwrap(), credential);
        assert!(core.gateway_credential("re/mote").is_err());
        core.stop(|| {}).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateway_credentials_hold_across_a_restart() {
    let directory = tempfile::tempdir().unwrap();
    let start = || {
        let mut config = core_config(directory.path());
        config.core_bind = Some("127.0.0.1:0".parse().unwrap());
        Core::start(config, || {})
    };
    let core = start().await.unwrap();
    let credential = core.gateway_credential("remote").unwrap();
    core.stop(|| {}).await.unwrap();

    let core = start().await.unwrap();
    let mut client = CoreClient::connect(format!("http://{}", core.network_address().unwrap())).await.unwrap();
    let mut updates = client.subscribe(authorized(gateway_topic("remote"), &credential)).await.unwrap().into_inner();
    assert!(updates.message().await.unwrap().unwrap().error.is_none());
    drop(updates);
    core.stop(|| {}).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_serves_control_until_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let config = core_config(directory.path());
    let control_record = config.control_record.clone();
    let core = Core::start(config, || {}).await.unwrap();
    let control: ControlConnection = chunk_service::read(&control_record).unwrap();
    let mut client = CoreClient::connect(control.endpoint).await.unwrap();
    let nodes = SubscribeRequest { topic: "nodes".into(), ..SubscribeRequest::default() };
    let mut updates = client.subscribe(authorized(nodes, &control.token)).await.unwrap().into_inner();
    let snapshot = updates.message().await.unwrap().unwrap();
    assert!(snapshot.snapshot && snapshot.error.is_none());
    drop(updates);
    core.stop(|| {}).await.unwrap();
    assert!(!control_record.exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_core_keeps_its_gateway_id_and_credential() {
    let directory = tempfile::tempdir().unwrap();
    let mut gateways = Vec::new();
    for _ in 0..2 {
        let config = core_config(directory.path());
        let core = Core::start(config, || {}).await.unwrap();
        gateways.push(core.route().unwrap().gateway);
        core.stop(|| {}).await.unwrap();
    }
    assert_eq!(gateways[0].id, gateways[1].id);
    assert_eq!(gateways[0].credential, gateways[1].credential);
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_deletes_control_files_only_once_surviving_jvms_have_stopped() {
    deletes_control_files_only_once_surviving_jvms_have_stopped(false).await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_with_a_launcher_still_stops_surviving_local_jvms() {
    deletes_control_files_only_once_surviving_jvms_have_stopped(true).await;
}

#[cfg(unix)]
async fn deletes_control_files_only_once_surviving_jvms_have_stopped(launcher: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut config = core_config(directory.path());
    config.fresh = true;
    let nodes = config.state.join("control").join("nodes");
    std::fs::create_dir_all(&nodes).unwrap();
    // A JVM of the previous session still holds its launch marker's lock, and never re-attaches.
    let marker = nodes.join("5f1d3c9e-2a4b-4c8d-9e6f-0a1b2c3d4e5f.launch");
    std::fs::write(&marker, b"{}").unwrap();
    let lock = std::fs::File::open(&marker).unwrap();
    lock.try_lock().unwrap();
    let mut jvm = std::process::Command::new("sleep").arg("60").stdin(lock).spawn().unwrap();

    let starting = if launcher {
        let machines = std::sync::Arc::new(Machines::default());
        tokio::spawn(Core::start_with_launcher(config, RunnerConfig::new(machines)))
    } else {
        tokio::spawn(Core::start(config, || {}))
    };
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!starting.is_finished());
    assert!(marker.exists());
    jvm.kill().unwrap();
    jvm.wait().unwrap();
    let core = tokio::time::timeout(Duration::from_secs(30), starting).await.unwrap().unwrap().unwrap();
    assert!(!marker.exists());
    core.stop(|| {}).await.unwrap();
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_stops_a_survivor_that_re_attaches_at_its_launch_records_address_once_that_is_free() {
    stops_a_survivor_at_its_previous_control_address(true).await;
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_stops_a_survivor_without_a_recorded_address_at_the_previous_discovery_address() {
    stops_a_survivor_at_its_previous_control_address(false).await;
}

#[cfg(target_os = "linux")]
async fn stops_a_survivor_at_its_previous_control_address(recorded: bool) {
    let directory = tempfile::tempdir().unwrap();
    let mut config = core_config(directory.path());
    config.fresh = true;
    // The survivor's control served elsewhere; another process holds that address for now.
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let previous = occupied.local_addr().unwrap();
    let endpoint = format!("http://{previous}");
    let nodes = config.state.join("control").join("nodes");
    std::fs::create_dir_all(&nodes).unwrap();
    let record = if recorded {
        // A stale discovery record names neither that address nor a credential this start has.
        ControlConnection { endpoint: "http://127.0.0.1:1".into(), token: "stale".into() }
    } else {
        // An older launch record names no address, so the previous control's discovery record is its only evidence.
        ControlConnection { endpoint: endpoint.clone(), token: "previous".into() }
    };
    std::fs::write(&config.control_record, serde_json::to_vec(&record).unwrap()).unwrap();
    let id = "5f1d3c9e-2a4b-4c8d-9e6f-0a1b2c3d4e5f";
    let marker = nodes.join(format!("{id}.launch"));
    // The launch record of process `survivor`, whose credential is `survivor-credential`.
    let digest = "f81f7f42445b7b8d50607fb2be1213427da19382f3aa9bbd41d0c56c050fcc74";
    let mut launch = serde_json::json!({"process_id": "survivor", "generation": 1, "token_sha256": digest});
    if recorded {
        launch["control_endpoint"] = endpoint.clone().into();
    }
    std::fs::write(&marker, launch.to_string()).unwrap();
    let lock = std::fs::File::open(&marker).unwrap();
    lock.try_lock().unwrap();
    let mut jvm = std::process::Command::new("sleep").arg("60").stdin(lock).spawn().unwrap();
    // As at launch, its PID and start time are recorded, which is how control kills a JVM it did not spawn.
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", jvm.id())).unwrap();
    let started: u64 = stat.rsplit_once(')').unwrap().1.split_whitespace().nth(19).unwrap().parse().unwrap();
    let pid = serde_json::json!({"pid": jvm.id(), "started": started});
    std::fs::write(nodes.join(format!("{id}.pid")), pid.to_string()).unwrap();
    // Whether the marker and previous discovery record were unchanged the last time they were seen while it ran.
    let evidence: Vec<_> =
        [&marker, &config.control_record].map(|path| (path.clone(), std::fs::read(path).unwrap())).into();
    let watched = tokio::task::spawn_blocking(move || {
        let mut unchanged = true;
        loop {
            let seen = evidence.iter().all(|(path, bytes)| std::fs::read(path).ok().as_ref() == Some(bytes));
            if jvm.try_wait().unwrap().is_some() {
                return unchanged;
            }
            unchanged = seen;
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    let registration = JvmRegistration {
        process_id: "survivor".into(),
        generation: 1,
        app: "app".into(),
        profile: "small".into(),
        artifact_digest: "artifact".into(),
        deployment: "previous".into(),
        player_endpoint: "127.0.0.1:1".into(),
        protocol: 779,
    };
    // Like a JVM, it retries registering at the endpoint it was launched with, until control answers.
    tokio::spawn(async move {
        loop {
            let attempt = async {
                let mut client = CoreClient::connect(endpoint.clone()).await.ok()?;
                let call = CallRequest {
                    method: "chunk:register".into(),
                    arguments: registration.encode_to_vec(),
                    ..CallRequest::default()
                };
                client.call(authorized(call, "survivor-credential")).await.ok()
            };
            if let Ok(Some(_)) = tokio::time::timeout(Duration::from_millis(500), attempt).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });

    let starting = tokio::spawn(Core::start(config, || {}));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!watched.is_finished());
    drop(occupied);
    let core = tokio::time::timeout(Duration::from_secs(30), starting).await.unwrap().unwrap().unwrap();
    assert!(watched.await.unwrap());
    assert!(!marker.exists());
    assert_ne!(core.control_connection().unwrap().endpoint, format!("http://{previous}"));
    core.stop(|| {}).await.unwrap();
}

const REMOTE: &str = "remote-1";

/// Records each machine release, which it confirms only while `stops` is set.
#[derive(Default)]
struct Machines {
    stops: std::sync::atomic::AtomicBool,
    released: std::sync::Mutex<Vec<String>>,
    /// What the launcher's own records name.
    launched: std::collections::BTreeSet<String>,
}

#[tonic::async_trait]
impl Launcher for Machines {
    async fn launch(
        &self,
        _: &str,
        _: &str,
        _: &LaunchSpec,
        _: &tokio_util::sync::CancellationToken,
    ) -> std::io::Result<()> {
        Err(std::io::Error::other("launches nothing"))
    }

    async fn release(&self, id: &str) -> std::io::Result<bool> {
        self.released.lock().unwrap().push(id.into());
        Ok(self.stops.load(std::sync::atomic::Ordering::Relaxed))
    }

    async fn launched(&self) -> std::io::Result<std::collections::BTreeSet<String>> {
        Ok(self.launched.clone())
    }
}

/// Records a launch on `REMOTE` whose machine runs until something releases it.
fn launched(core: &Core) {
    let launch = chunk_control::Launch {
        deployment: "test".into(),
        release: "release-1".into(),
        app: "lobby".into(),
        profile: "small".into(),
        process_id: "process-1".into(),
        generation: 1,
        boot: None,
    };
    core.control().unwrap().record_launch(REMOTE, launch).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_start_stops_every_recorded_remote_machine_before_forgetting_it() {
    let directory = tempfile::tempdir().unwrap();
    // Local JVMs ignore remote launch records, so this core leaves the machine running, as a crashed one would.
    let core = Core::start(core_config(directory.path()), || {}).await.unwrap();
    launched(&core);
    core.stop(|| {}).await.unwrap();
    // Only a launcher can stop the machine, so a fresh start without one refuses and keeps its record.
    let mut config = core_config(directory.path());
    config.fresh = true;
    let Err(error) = Core::start(config, || {}).await else { panic!("the remote machine may still run") };
    assert!(error.to_string().contains("launcher"), "{error}");

    let machines = std::sync::Arc::new(Machines::default());
    let fresh = || {
        let mut config = core_config(directory.path());
        config.fresh = true;
        Core::start_with_launcher(config, RunnerConfig::new(machines.clone()))
    };
    // A machine whose stop isn't confirmed keeps its record, and core doesn't start.
    assert!(fresh().await.is_err());
    assert_eq!(*machines.released.lock().unwrap(), [REMOTE]);
    machines.stops.store(true, std::sync::atomic::Ordering::Relaxed);
    let core = fresh().await.unwrap();
    assert_eq!(*machines.released.lock().unwrap(), [REMOTE, REMOTE]);
    assert!(core.control().unwrap().launch(REMOTE).is_none());
    core.stop(|| {}).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_whose_launch_control_lost_is_released_before_control_opens() {
    let directory = tempfile::tempdir().unwrap();
    let core = Core::start(core_config(directory.path()), || {}).await.unwrap();
    launched(&core);
    core.stop(|| {}).await.unwrap();
    // The launcher started REMOTE and another machine whose launch a restore of control's state lost.
    let launcher = std::sync::Arc::new(Machines {
        stops: true.into(),
        launched: [REMOTE.to_owned(), "lost-1".to_owned()].into(),
        ..Machines::default()
    });
    let core = Core::start_with_launcher(core_config(directory.path()), RunnerConfig::new(launcher.clone())).await;
    let core = core.unwrap();
    assert_eq!(*launcher.released.lock().unwrap(), ["lost-1"]);
    assert!(core.control().unwrap().launch(REMOTE).is_some());
    core.stop(|| {}).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn core_stops_remote_machines_once_its_store_stopped() {
    let directory = tempfile::tempdir().unwrap();
    let machines = std::sync::Arc::new(Machines::default());
    machines.stops.store(true, std::sync::atomic::Ordering::Relaxed);
    let config = core_config(directory.path());
    let core = Core::start_with_launcher(config, RunnerConfig::new(machines.clone())).await.unwrap();
    launched(&core);
    let backend = core.backend().unwrap();
    tokio::task::spawn_blocking(move || backend.stop()).await.unwrap();
    assert!(core.control().unwrap().store_stopped());

    // Control can't record the release, yet the machine stops, once, and so does core, whatever control reports.
    let stopped = tokio::time::timeout(Duration::from_secs(30), core.stop(|| {})).await;
    stopped.expect("core stopped").ok();
    assert_eq!(*machines.released.lock().unwrap(), [REMOTE]);
}
