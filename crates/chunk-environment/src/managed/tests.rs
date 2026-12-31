use super::release;
use crate::{
    CoreConfig, ManagementConfig,
    core::{AotCaches, Archives},
    limits::FileQuota,
};
use bytes::Bytes;
use chunk_contract::ControlConnection;
use chunk_management::v1::{
    AttachRequest, AttachResponse, DeploymentProgress, DeploymentState, DrainSettings, ObjectStore, ReleaseArtifact,
    ReportStatusRequest, Restore,
};
use chunk_proto::sync::v1::{
    CallRequest, JvmAotWrite, call_response::Outcome, core_client::CoreClient, error::Code, jvm_launch::Aot,
};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use prost::Message;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    fs,
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{Notify, mpsc, watch};
use tokio_util::sync::CancellationToken;

type Body = BoxBody<Bytes, Infallible>;

/// The parts of the management service a core uses to deploy.
struct Management {
    records: Mutex<Records>,
    desired: watch::Sender<AttachResponse>,
    /// The lease of the latest core attach, which fences every core attached before it.
    lease: watch::Sender<u64>,
    /// While set, attach streams deliver nothing, not even a fence, though each new attach still takes a lease.
    attach_held: watch::Sender<bool>,
    /// Notified when management fences a report.
    fencing: Notify,
    /// The reports management applied.
    reports: mpsc::UnboundedSender<ReportStatusRequest>,
    /// The lease and sequence of the latest applied report. A report that isn't later is ignored.
    accepted: Mutex<(u64, u64)>,
    /// How long reports of deployment progress wait before management handles them.
    progress_delay: Mutex<Duration>,
    /// How many of the next reports are refused as unavailable.
    unavailable_reports: Mutex<u32>,
    /// While set, reports are handled, but their responses never come.
    stall_reports: Mutex<bool>,
    archives: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Notified when a download of an archive whose path names it `stalled` starts. That download sends half of the
    /// archive, then nothing.
    stalled: Notify,
    /// ACTIVE reports for this deployment are refused as unavailable, notifying `refusal`.
    refused: Mutex<Option<String>>,
    refusal: Notify,
    capacity: Mutex<launcher::Capacities>,
    alarm: Mutex<suspend::Alarms>,
    /// The epoch of each core attach.
    epochs: Mutex<Vec<u64>>,
    /// The restored deployment each core attach of a fork names.
    restored: Mutex<Vec<String>>,
    /// The object storage each desired state grants.
    log_store: Mutex<Option<ObjectStore>>,
    /// The fork restore each desired state carries.
    restore: Mutex<Option<Restore>>,
    telemetry: Mutex<telemetry::Reports>,
    /// The drain settings each desired state carries, which management applies unless the environment sets its own.
    drain: Mutex<DrainSettings>,
}

/// Management's record of the environment's deployments, oldest first, kept by the rules of `packages/management`.
#[derive(Default)]
struct Records {
    revision: u64,
    deployments: Vec<(String, ReleaseArtifact, DeploymentState)>,
    /// The deployments whose desired state asks to stop the ones they replace.
    stopping: BTreeSet<String>,
}

impl Management {
    /// The lease a core attach takes, which a later one fences. Other attaches take none and are never fenced.
    fn claim(&self, attach: &AttachRequest) -> u64 {
        if !attach.core {
            return 0;
        }
        self.epochs.lock().unwrap().push(attach.epoch);
        if !attach.restored_deployment_id.is_empty() {
            self.restored.lock().unwrap().push(attach.restored_deployment_id.clone());
        }
        self.lease.send_modify(|lease| *lease += 1);
        *self.lease.borrow()
    }

    /// Supersedes the unfinished deployments with a new one.
    fn deploy(&self, deployment: &str, release: ReleaseArtifact) {
        let mut records = self.records.lock().unwrap();
        for (_, _, state) in &mut records.deployments {
            if matches!(state, DeploymentState::Pending | DeploymentState::InProgress) {
                *state = DeploymentState::Superseded;
            }
        }
        records.deployments.push((deployment.into(), release, DeploymentState::Pending));
        self.publish(&mut records);
    }

    fn record(&self, progress: &DeploymentProgress) {
        let mut records = self.records.lock().unwrap();
        let deployments = &mut records.deployments;
        let active = deployments.iter().position(|(_, _, state)| *state == DeploymentState::Active);
        let Some(index) = deployments.iter().position(|(id, _, _)| *id == progress.deployment_id) else { return };
        let state = deployments[index].2;
        let unfinished = matches!(state, DeploymentState::Pending | DeploymentState::InProgress);
        match progress.state() {
            DeploymentState::InProgress if state == DeploymentState::Pending => {
                deployments[index].2 = DeploymentState::InProgress;
            }
            // A superseded deployment the environment activated still replaces an older active one.
            DeploymentState::Active
                if unfinished
                    || (state == DeploymentState::Superseded && active.is_none_or(|active| active < index)) =>
            {
                if let Some(active) = active {
                    deployments[active].2 = DeploymentState::Superseded;
                }
                deployments[index].2 = DeploymentState::Active;
            }
            DeploymentState::Failed if unfinished => {
                deployments[index].2 = DeploymentState::Failed;
                self.publish(&mut records);
            }
            _ => {}
        }
    }

    /// Desires the newest deployment that neither failed nor was superseded, as a new revision.
    fn publish(&self, records: &mut Records) {
        records.revision += 1;
        let served = records.deployments.iter().rev().find(|(_, _, state)| {
            matches!(state, DeploymentState::Pending | DeploymentState::InProgress | DeploymentState::Active)
        });
        self.desired.send_replace(AttachResponse {
            revision: records.revision,
            environment_id: "env_test".into(),
            project_id: "prj_test".into(),
            deployment_id: served.map(|(id, _, _)| id.clone()).unwrap_or_default(),
            release: served.map(|(_, release, _)| release.clone()),
            log_store: self.log_store.lock().unwrap().clone(),
            restore: self.restore.lock().unwrap().clone(),
            stop_previous: served.is_some_and(|(id, _, _)| records.stopping.contains(id)),
            drain: Some(*self.drain.lock().unwrap()),
            ..Default::default()
        });
    }
}

fn envelope(flags: u8, payload: &[u8]) -> Bytes {
    let mut frame = vec![flags];
    frame.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(payload);
    frame.into()
}

const FENCED: &str = r#"{"code":"failed_precondition","message":"a newer core attached"}"#;
const UNAVAILABLE: &str = r#"{"code":"unavailable","message":"try again"}"#;

async fn handle(
    management: Arc<Management>,
    request: hyper::Request<Incoming>,
) -> Result<hyper::Response<Body>, Infallible> {
    let path = request.uri().path().to_owned();
    assert_eq!(request.headers()["authorization"], "Bearer secret");
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let response = hyper::Response::builder();
    let (sender, receiver) = mpsc::channel(4);
    let streamed = StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(receiver)).boxed();
    Ok(match path.as_str() {
        "/chunk.management.v1.EnvironmentService/Attach" => {
            let attach = AttachRequest::decode(&body[5..]).unwrap();
            assert!(!attach.instance_id.is_empty() && !attach.version.is_empty());
            let (core, lease) = (attach.core, management.claim(&attach));
            let (mut desired, mut leases) = (management.desired.subscribe(), management.lease.subscribe());
            let mut held = management.attach_held.subscribe();
            tokio::spawn(async move {
                loop {
                    _ = held.wait_for(|held| !*held).await;
                    let message = AttachResponse { lease, ..desired.borrow_and_update().clone() };
                    if sender.send(Ok(Frame::data(envelope(0, &message.encode_to_vec())))).await.is_err() {
                        return;
                    }
                    tokio::select! {
                        changed = desired.changed() => if changed.is_err() { return },
                        _ = async { leases.wait_for(|latest| core && *latest > lease).await.map(|_| ()) } => {
                            _ = held.wait_for(|held| !*held).await;
                            let end = format!(r#"{{"error":{FENCED}}}"#);
                            _ = sender.send(Ok(Frame::data(envelope(2, end.as_bytes())))).await;
                            return;
                        }
                    }
                }
            });
            response.header("content-type", "application/connect+proto").body(streamed).unwrap()
        }
        "/chunk.management.v1.EnvironmentService/ReportStatus" => {
            let report = ReportStatusRequest::decode(body).unwrap();
            let stall = *management.stall_reports.lock().unwrap();
            let delay = *management.progress_delay.lock().unwrap();
            if report.deployment.is_some() && !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let progress = report.deployment.clone().unwrap_or_default();
            let refused = progress.state() == DeploymentState::Active
                && management.refused.lock().unwrap().as_ref() == Some(&progress.deployment_id);
            let unavailable = {
                let mut remaining = management.unavailable_reports.lock().unwrap();
                let unavailable = *remaining > 0;
                *remaining = remaining.saturating_sub(1);
                unavailable
            };
            let error = if report.lease < *management.lease.borrow() {
                management.fencing.notify_one();
                Some((400, FENCED))
            } else if refused || unavailable {
                management.refusal.notify_one();
                Some((503, UNAVAILABLE))
            } else {
                let mut accepted = management.accepted.lock().unwrap();
                if (report.lease, report.sequence) > *accepted {
                    *accepted = (report.lease, report.sequence);
                    management.record(&progress);
                    management.reports.send(report).unwrap();
                }
                None
            };
            if stall {
                std::future::pending::<()>().await;
            }
            match error {
                Some((status, error)) => response
                    .status(status)
                    .header("content-type", "application/json")
                    .body(Full::new(error.into()).boxed())
                    .unwrap(),
                None => response.header("content-type", "application/proto").body(Full::default().boxed()).unwrap(),
            }
        }
        _ if path.ends_with("Capacity") => launcher::serve(&management, &path, &body).await,
        "/chunk.management.v1.EnvironmentService/SetWakeAlarm" => suspend::serve(&management, &body).await,
        _ if path.starts_with("/chunk.management.v1.EnvironmentService/Report") => {
            telemetry::serve(&management, &path, &body)
        }
        _ if path.contains("unavailable") => response.status(503).body(Full::default().boxed()).unwrap(),
        _ if path.contains("stalled") => {
            let archive = management.archives.lock().unwrap().get(&path).cloned().unwrap();
            management.stalled.notify_one();
            tokio::spawn(async move {
                _ = sender.send(Ok(Frame::data(Bytes::copy_from_slice(&archive[..archive.len() / 2])))).await;
                std::future::pending::<()>().await;
                drop(sender);
            });
            response.body(streamed).unwrap()
        }
        _ => {
            let archive = management.archives.lock().unwrap().get(&path).cloned().unwrap();
            response.body(Full::new(archive.into()).boxed()).unwrap()
        }
    })
}

async fn serve(management: Arc<Management>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let management = management.clone();
            let service = hyper::service::service_fn(move |request| handle(management.clone(), request));
            let io = hyper_util::rt::TokioIo::new(stream);
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(io, service));
        }
    });
    format!("http://{address}")
}

/// A one-app release, as `chunk build` publishes it, whose `status` query returns `status`.
fn publish(root: &Path, status: u8) -> std::path::PathBuf {
    let (project, backend) = (root.join("project"), root.join("backend"));
    fs::create_dir_all(project.join("apps/lobby")).unwrap();
    fs::create_dir_all(&backend).unwrap();
    fs::write(
        project.join("chunk.toml"),
        "[local]\nenvironment='local'\nmachine_profile='small'\ncapacity=16\nmax_processes=4\n\
         [local.profiles.small]\nmemory_mib=512\nmax_sessions=2\n",
    )
    .unwrap();
    fs::write(project.join("apps/lobby/app.ts"), "export default defineApp({id:'lobby'});").unwrap();
    fs::write(project.join("apps/lobby/build.gradle.kts"), "").unwrap();
    let source = format!(
        "export function status() {{ return {status}; }}\n\
         export function hold(ctx, args) {{ return ctx.scheduler.runAt(args.at, 'flow', null); }}\n\
         export function flow() {{ return null; }}\n\
         export function wait(ctx) {{ ctx.sleep(30000); return null; }}"
    );
    fs::write(backend.join("backend.wasm"), crate::tests::module(&source)).unwrap();
    fs::write(backend.join("contract.json"), r#"{"contract_version":3,"tables":{},"functions":{"status":{"kind":"query","visibility":"public","export":"status","arguments":{"type":"null"},"result":{"type":"integer"}},"hold":{"kind":"mutation","visibility":"public","export":"hold","arguments":{"type":"object","fields":{"at":{"schema":{"type":"integer"}}}},"result":{"type":"string"}},"flow":{"kind":"action","visibility":"internal","export":"flow","arguments":{"type":"null"},"result":{"type":"null"}},"wait":{"kind":"action","visibility":"public","export":"wait","arguments":{"type":"null"},"result":{"type":"null"}}},"domains":{"version":1,"scopes":{"":{"parent":null},"lobby":{"parent":""}},"apps":{"lobby":"lobby"},"hooks":{}}}"#).unwrap();
    let mut jar = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let class = vec![0xca, 0xfe, 0xba, 0xbe, 0, 0, 0, 69, 1];
    for (name, bytes) in [
        ("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\r\nMain-Class: sample.lobby.Provider\r\n\r\n".to_vec()),
        ("sample/lobby/Provider.class", class),
    ] {
        jar.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        jar.write_all(&bytes).unwrap();
    }
    fs::write(root.join("lobby.jar"), jar.finish().unwrap().into_inner()).unwrap();
    let descriptor = serde_json::json!({
        "version": 4, "java": {"version": 25, "executable": root.join("jdk/bin/java")},
        "apps": [{"id": "lobby", "jar": root.join("lobby.jar"), "classpath": [], "java_version": 25, "sessions": ["default"]}]
    });
    let jvm_descriptor = root.join("artifacts.json");
    fs::write(&jvm_descriptor, descriptor.to_string()).unwrap();
    let inputs = chunk_build::ReleaseInputs {
        project,
        backend,
        jvm_descriptor: Some(jvm_descriptor),
        executables: BTreeMap::new(),
        platform: chunk_contract::platform(),
        archive: true,
    };
    chunk_build::publish_release(&inputs, &root.join("dist")).unwrap().archive.unwrap()
}

/// An intact archive whose release fails verification.
fn invalid() -> Vec<u8> {
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
    let mut header = tar::Header::new_gnu();
    header.set_size(2);
    header.set_mode(0o644);
    archive.append_data(&mut header, "release.json", &b"{}"[..]).unwrap();
    archive.into_inner().unwrap().finish().unwrap()
}

fn artifact(management: &Management, url: &str, release_id: &str, bytes: Vec<u8>) -> ReleaseArtifact {
    let path = format!("/releases/{release_id}.tar.gz");
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let size_bytes = bytes.len() as u64;
    management.archives.lock().unwrap().insert(path.clone(), bytes);
    ReleaseArtifact { release_id: release_id.into(), url: format!("{url}{path}"), sha256, size_bytes }
}

/// Whether the backend holds `deployment`: a CLI call to the `status` query every test release declares fails its
/// contract only once the deployment isn't resident. `None` while the backend releases it, since it refuses calls to a
/// deployment it is releasing as unavailable.
async fn serves(record: &Path, deployment: &str) -> Option<bool> {
    let control: ControlConnection = chunk_service::read(record).unwrap();
    let call = CallRequest {
        method: "status".into(),
        arguments: b"null".to_vec(),
        deployment: deployment.into(),
        ..CallRequest::default()
    };
    let mut request = tonic::Request::new(call);
    request.metadata_mut().insert("authorization", format!("Bearer {}", control.token).parse().unwrap());
    let response = CoreClient::connect(control.endpoint).await.unwrap().call(request).await.unwrap().into_inner();
    match response.outcome {
        Some(Outcome::Result(_)) => Some(true),
        Some(Outcome::Error(error)) if error.code() == Code::Contract => Some(false),
        Some(Outcome::Error(error)) if error.code() == Code::Unavailable => None,
        outcome => panic!("{deployment}: {outcome:?}"),
    }
}

/// A fake management service with one published release, and the state directory of the core it deploys.
struct Harness {
    directory: tempfile::TempDir,
    management: Arc<Management>,
    url: String,
    reported: mpsc::UnboundedReceiver<ReportStatusRequest>,
    /// The lease, revision and progress of the report [`Harness::expect`] returned last.
    expected: Option<(u64, u64, DeploymentProgress)>,
    release: (String, Vec<u8>),
}

impl Harness {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let archive = publish(directory.path(), 1);
        let release_id = archive.file_name().unwrap().to_str().unwrap().trim_end_matches(".tar.gz").to_owned();
        let (reports, reported) = mpsc::unbounded_channel();
        let management = Arc::new(Management {
            records: Mutex::default(),
            desired: watch::Sender::new(AttachResponse::default()),
            lease: watch::Sender::new(0),
            attach_held: watch::Sender::new(false),
            fencing: Notify::new(),
            reports,
            accepted: Mutex::default(),
            progress_delay: Mutex::default(),
            unavailable_reports: Mutex::default(),
            stall_reports: Mutex::default(),
            archives: Mutex::default(),
            stalled: Notify::new(),
            refused: Mutex::default(),
            refusal: Notify::new(),
            capacity: Mutex::default(),
            alarm: Mutex::default(),
            epochs: Mutex::default(),
            restored: Mutex::default(),
            log_store: Mutex::default(),
            restore: Mutex::default(),
            telemetry: Mutex::default(),
            drain: Mutex::new(DrainSettings { max_age_seconds: 3 * 3600, deadline_seconds: 4 * 3600 }),
        });
        let url = serve(management.clone()).await;
        let release = (release_id, fs::read(&archive).unwrap());
        Self { directory, management, url, reported, expected: None, release }
    }

    fn valid(&self) -> ReleaseArtifact {
        artifact(&self.management, &self.url, &self.release.0, self.release.1.clone())
    }

    /// The published release, downloaded from a path under `/<route>/`.
    fn valid_at(&self, route: &str) -> ReleaseArtifact {
        let path = format!("/{route}/{}.tar.gz", self.release.0);
        self.management.archives.lock().unwrap().insert(path.clone(), self.release.1.clone());
        ReleaseArtifact { url: format!("{}{path}", self.url), ..self.valid() }
    }

    fn stalled(&self) -> ReleaseArtifact {
        artifact(&self.management, &self.url, "stalled", self.release.1.clone())
    }

    fn deploy(&self, deployment: &str, release: ReleaseArtifact) {
        self.management.deploy(deployment, release);
    }

    /// Like [`Harness::deploy`], with a desired state that stops the deployments it replaces.
    fn deploy_stopping(&self, deployment: &str, release: ReleaseArtifact) {
        self.management.records.lock().unwrap().stopping.insert(deployment.into());
        self.management.deploy(deployment, release);
    }

    fn management_config(&self) -> ManagementConfig {
        ManagementConfig { url: self.url.clone(), token: "secret".into(), suspend_after: None }
    }

    fn state(&self) -> std::path::PathBuf {
        self.directory.path().join("state")
    }

    fn archive(&self, release_id: &str) -> std::path::PathBuf {
        self.state().join("archives").join(format!("{release_id}.tar.gz"))
    }

    fn core(&self) -> CoreConfig {
        let state = self.state();
        CoreConfig {
            bundle: None,
            environment: "env_test".into(),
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
            defers_retirement: true,
            replication: None,
            fork: None,
            executor: chunk_backend::Executor::InProcess,
            limits: crate::CoreLimits::default(),
        }
    }

    /// Leaves `count` backend versions resident that control never ran, as a run that crashed after each commit would.
    async fn abandon(&self, count: usize) {
        let core = crate::Core::start(self.core(), || {}).await.unwrap();
        self.abandon_in(&core, count).await;
        core.stop(|| {}).await.unwrap();
    }

    /// Deploys `count` versions to `core` that nothing serves.
    async fn abandon_in(&self, core: &crate::Core, count: usize) {
        let status = chunk_contract::Function {
            kind: chunk_contract::FunctionKind::Query,
            visibility: chunk_contract::Visibility::Public,
            export: "status".into(),
            arguments: chunk_contract::Schema::Null,
            result: chunk_contract::Schema::Integer,
        };
        for index in 0..count {
            let bundle = chunk_contract::Deployment {
                contracts: chunk_contract::Contracts::default(),
                contract_version: chunk_contract::CONTRACT_VERSION,
                id: format!("dep_abandoned_{index}"),
                module: crate::tests::module("export function status() { return 1; }"),
                tables: BTreeMap::new(),
                functions: BTreeMap::from([("status".into(), status.clone())]),
            };
            core.deploy(bundle).await.unwrap();
        }
    }

    fn start(&self) -> (CancellationToken, tokio::task::JoinHandle<std::io::Result<()>>) {
        self.start_bounded(crate::RELEASE_TIMEOUT)
    }

    /// Runs core, which leaves the machine stops still unconfirmed `release_bound` into shutdown to management.
    fn start_bounded(
        &self,
        release_bound: Duration,
    ) -> (CancellationToken, tokio::task::JoinHandle<std::io::Result<()>>) {
        let stop = CancellationToken::new();
        let stops = (stop.clone(), CancellationToken::new());
        let running = crate::run_core(self.core(), self.management_config(), stops, release_bound);
        (stop, tokio::spawn(running))
    }

    /// Runs core, whose stop hands its machines over to the next one.
    fn start_handing_over(&self) -> (CancellationToken, tokio::task::JoinHandle<std::io::Result<()>>) {
        let (stop, handed_over) = (CancellationToken::new(), CancellationToken::new());
        handed_over.cancel();
        let stops = (stop.clone(), handed_over);
        let running = crate::run_core(self.core(), self.management_config(), stops, crate::RELEASE_TIMEOUT);
        (stop, tokio::spawn(running))
    }

    /// The next report of deployment progress, which must be under the latest lease. Reports without progress are
    /// skipped, as are heartbeats that carried the progress of the report returned last while it was in flight.
    async fn expect(&mut self, revision: u64, deployment: &str, state: DeploymentState) -> ReportStatusRequest {
        let report = loop {
            let report = tokio::time::timeout(Duration::from_secs(60), self.reported.recv()).await.unwrap().unwrap();
            let Some(progress) = &report.deployment else { continue };
            let seen = (report.lease, report.desired_revision, progress.clone());
            if self.expected.as_ref() != Some(&seen) {
                self.expected = Some(seen);
                break report;
            }
        };
        assert_eq!((report.lease, report.desired_revision), (*self.management.lease.borrow(), revision));
        let progress = report.deployment.as_ref().unwrap();
        assert_eq!((progress.deployment_id.as_str(), progress.state()), (deployment, state));
        report
    }

    /// Waits until management refuses an ACTIVE report.
    async fn refused(&self) {
        tokio::time::timeout(Duration::from_secs(60), self.management.refusal.notified()).await.unwrap();
    }

    async fn serves(&self, deployment: &str) -> bool {
        let serves = serves(&self.state().join("control.json"), deployment).await;
        serves.unwrap_or_else(|| panic!("{deployment} is unavailable"))
    }

    /// Waits until the backend no longer holds `deployment`.
    async fn released(&self, deployment: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        while serves(&self.state().join("control.json"), deployment).await != Some(false) {
            assert!(tokio::time::Instant::now() < deadline, "{deployment} was never released");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_the_replaced_deployment_until_management_accepts_the_next_and_falls_back_to_it() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (stop, running) = harness.start();
    let first = harness.expect(1, "dep_a", DeploymentState::InProgress).await.sequence;
    let second = harness.expect(1, "dep_a", DeploymentState::Active).await.sequence;
    assert!(first < second);
    let kept = fs::read(harness.archive(&harness.release.0)).unwrap();
    assert_eq!(Sha256::digest(&kept), Sha256::digest(&harness.release.1));

    // dep_b activates, but its report fails until dep_c has superseded it.
    *harness.management.refused.lock().unwrap() = Some("dep_b".into());
    harness.deploy("dep_b", harness.valid());
    harness.expect(2, "dep_b", DeploymentState::InProgress).await;
    harness.refused().await;
    harness.deploy("dep_c", artifact(&harness.management, &harness.url, "rejected", invalid()));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(harness.serves("dep_a").await && harness.serves("dep_b").await);
    *harness.management.refused.lock().unwrap() = None;

    // Attached again, the core reports dep_b before it starts on dep_c.
    harness.expect(3, "dep_b", DeploymentState::Active).await;
    harness.expect(3, "dep_c", DeploymentState::InProgress).await;
    let message = harness.expect(3, "dep_c", DeploymentState::Failed).await.deployment.unwrap().message;
    assert!(
        message.starts_with("release rejected fails verification") && message.len() <= super::MAX_MESSAGE_BYTES,
        "{message}"
    );

    // Management falls back to dep_b, which keeps serving without deploying again, and dep_a retires.
    harness.expect(4, "dep_b", DeploymentState::Active).await;
    harness.released("dep_a").await;
    assert!(harness.serves("dep_b").await);
    assert!(!harness.state().join("releases/rejected").exists() && !harness.archive("rejected").exists());
    assert!(!running.is_finished());

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_previous_activation_stops_every_resident_deployment_even_across_a_restart() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;
    harness.deploy("dep_b", harness.valid());
    harness.expect(2, "dep_b", DeploymentState::InProgress).await;
    let active = harness.expect(2, "dep_b", DeploymentState::Active).await;
    assert!(active.resident_deployment_ids.contains(&"dep_b".to_owned()), "{:?}", active.resident_deployment_ids);
    assert!(active.resident_deployments_known);

    // dep_c stops dep_a and dep_b, but management doesn't accept it, so dep_b stays as its fallback. Then dep_d
    // arrives before dep_b stops.
    *harness.management.refused.lock().unwrap() = Some("dep_c".into());
    harness.deploy_stopping("dep_c", harness.valid());
    harness.expect(3, "dep_c", DeploymentState::InProgress).await;
    harness.refused().await;
    harness.deploy("dep_d", artifact(&harness.management, &harness.url, "rejected", invalid()));
    harness.released("dep_a").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(harness.serves("dep_b").await);
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();

    // A crash after dep_d's record was written, before control activated it, leaves dep_c's predecessor as it was,
    // and control keeps dep_b's stop.
    let activations = harness.state().join("managed.json");
    let mut recorded: serde_json::Value = serde_json::from_slice(&fs::read(&activations).unwrap()).unwrap();
    recorded["pending"] = serde_json::json!({"predecessor": "dep_c", "activated": "dep_d"});
    fs::write(&activations, recorded.to_string()).unwrap();

    // Restarted, the core still stops dep_b once management accepts dep_c.
    let (stop, running) = harness.start();
    harness.refused().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(harness.serves("dep_b").await);
    *harness.management.refused.lock().unwrap() = None;
    harness.expect(4, "dep_c", DeploymentState::Active).await;
    harness.expect(4, "dep_d", DeploymentState::InProgress).await;
    harness.expect(4, "dep_d", DeploymentState::Failed).await;
    harness.expect(5, "dep_c", DeploymentState::Active).await;
    harness.released("dep_b").await;

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deployment_superseded_mid_download_never_activates_and_a_fenced_core_stops() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (_stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;

    harness.deploy("dep_b", harness.stalled());
    harness.expect(2, "dep_b", DeploymentState::InProgress).await;
    harness.management.stalled.notified().await;
    harness.deploy("dep_c", harness.valid());
    // Had dep_b activated, its report would arrive first.
    harness.expect(3, "dep_c", DeploymentState::InProgress).await;
    harness.expect(3, "dep_c", DeploymentState::Active).await;
    assert!(harness.serves("dep_c").await && !harness.serves("dep_b").await);
    harness.released("dep_a").await;

    harness.management.lease.send_modify(|lease| *lease += 1);
    let error = tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap_err();
    assert!(error.to_string().contains("fenced"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restarts_retire_only_what_management_no_longer_needs() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;
    harness.deploy("dep_b", harness.stalled());
    harness.expect(2, "dep_b", DeploymentState::InProgress).await;
    harness.management.stalled.notified().await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
    // With dep_a, these fill the backend's 16 versions, so dep_c deploys only once they retire.
    harness.abandon(15).await;

    let abandoned = harness.state().join("releases/.unpack-abandoned");
    fs::create_dir_all(&abandoned).unwrap();
    let unused = harness.state().join("releases/unused");
    fs::create_dir_all(&unused).unwrap();
    let (abandoned_archive, unused_archive) = (harness.archive(".abandoned"), harness.archive("unused"));
    fs::write(&abandoned_archive, b"partial").unwrap();
    fs::write(&unused_archive, b"unused").unwrap();
    let installed = harness.state().join("releases").join(&harness.release.0);
    fs::write(installed.join("backend.wasm"), "tampered").unwrap();
    // Its download unavailable, dep_c's release is installed again from the archive kept for it.
    harness.deploy("dep_c", harness.valid_at("unavailable"));
    let (stop, running) = harness.start();
    harness.expect(3, "dep_c", DeploymentState::InProgress).await;
    harness.expect(3, "dep_c", DeploymentState::Active).await;
    harness.released("dep_a").await;
    harness.released("dep_abandoned_0").await;
    assert!(harness.serves("dep_c").await);
    assert!(!abandoned.exists() && !unused.exists());
    assert!(!abandoned_archive.exists() && !unused_archive.exists());
    assert_eq!(chunk_build::verify_release(&installed).unwrap().id, harness.release.0);

    // dep_d activates, but the core stops before management accepts it, and dep_e supersedes it meanwhile.
    // The drain of dep_c, which dep_d replaced, expires while the core is down.
    *harness.management.refused.lock().unwrap() = Some("dep_d".into());
    harness.management.drain.lock().unwrap().deadline_seconds = 1;
    harness.deploy("dep_d", harness.valid());
    harness.expect(4, "dep_d", DeploymentState::InProgress).await;
    harness.refused().await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
    tokio::time::sleep(Duration::from_secs(2)).await;
    harness.deploy("dep_e", artifact(&harness.management, &harness.url, "rejected", invalid()));

    // Restarted, the core keeps dep_c until management accepts dep_d, which it falls back to once dep_e fails.
    let (stop, running) = harness.start();
    harness.refused().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(harness.serves("dep_c").await && harness.serves("dep_d").await);
    *harness.management.refused.lock().unwrap() = None;
    harness.expect(5, "dep_d", DeploymentState::Active).await;
    harness.expect(5, "dep_e", DeploymentState::InProgress).await;
    harness.expect(5, "dep_e", DeploymentState::Failed).await;
    harness.expect(6, "dep_d", DeploymentState::Active).await;
    harness.released("dep_c").await;
    assert!(harness.serves("dep_d").await);
    assert!(!harness.state().join("managed.json").exists());

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unfinished_archive_repair_leaves_the_serving_release_installed() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;

    // dep_b runs the same release, whose kept archive is corrupt, and dep_c supersedes it mid-download.
    fs::write(harness.archive(&harness.release.0), b"corrupt").unwrap();
    harness.deploy("dep_b", harness.valid_at("stalled"));
    harness.expect(2, "dep_b", DeploymentState::InProgress).await;
    harness.management.stalled.notified().await;
    harness.deploy("dep_c", artifact(&harness.management, &harness.url, "rejected", invalid()));
    harness.expect(3, "dep_c", DeploymentState::InProgress).await;
    harness.expect(3, "dep_c", DeploymentState::Failed).await;

    // Management falls back to dep_a, which serves from its untouched install.
    harness.expect(4, "dep_a", DeploymentState::Active).await;
    let installed = harness.state().join("releases").join(&harness.release.0);
    assert_eq!(chunk_build::verify_release(&installed).unwrap().id, harness.release.0);
    assert!(harness.serves("dep_a").await);
    assert!(!harness.archive(&harness.release.0).exists());

    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
}

#[tokio::test]
async fn reclaiming_a_release_forgets_its_archive_and_a_restart_restores_the_retained_one() {
    let harness = Harness::new().await;
    let second = publish(&harness.directory.path().join("second"), 2);
    let id = second.file_name().unwrap().to_str().unwrap().trim_end_matches(".tar.gz").to_owned();
    let second = artifact(&harness.management, &harness.url, &id, fs::read(second).unwrap());
    let first = harness.valid();
    assert_ne!(first.release_id, second.release_id);
    let client = chunk_management::Client::new(harness.url.clone()).with_token("secret");
    let lookup = Arc::new(Archives::default());
    let store = release::Store::new(&harness.state(), lookup.clone(), None);
    for artifact in [&first, &second] {
        release::load(&client, &store, artifact, &CancellationToken::new()).await.unwrap().unwrap();
    }
    let kept = lookup.get(&second.release_id).unwrap();
    assert_eq!((kept.sha256.as_str(), kept.size), (second.sha256.as_str(), second.size_bytes));
    assert_eq!(format!("{:x}", Sha256::digest(fs::read(&kept.path).unwrap())), second.sha256);

    let aot = harness.state().join("aot");
    for release in [&first.release_id, &second.release_id] {
        fs::create_dir_all(aot.join(release).join("lobby")).unwrap();
        fs::write(aot.join(release).join("lobby/runtime"), b"cache").unwrap();
    }
    let aside = release::set_aside(&store, BTreeSet::from([second.release_id.clone()]));
    release::remove(aside).await.unwrap();
    assert!(lookup.get(&first.release_id).is_none() && !harness.archive(&first.release_id).exists());
    let releases = harness.state().join("releases");
    assert!(!releases.join(&first.release_id).exists() && releases.join(&second.release_id).exists());
    // A release's AOT caches go with it.
    assert!(!aot.join(&first.release_id).exists() && aot.join(&second.release_id).join("lobby/runtime").exists());
    assert_eq!(lookup.get(&second.release_id).as_ref(), Some(&kept));

    // Restarted, core looks the retained release's archive up again only while it matches the recorded digest.
    let restart = || async {
        let lookup = Arc::new(Archives::default());
        let retained = BTreeSet::from([first.release_id.clone(), second.release_id.clone()]);
        release::restore(&release::Store::new(&harness.state(), lookup.clone(), None), retained).await.unwrap();
        (lookup.get(&first.release_id), lookup.get(&second.release_id))
    };
    assert_eq!(restart().await, (None, Some(kept.clone())));
    let mut corrupt = fs::read(&kept.path).unwrap();
    corrupt[0] ^= 1;
    fs::write(&kept.path, corrupt).unwrap();
    assert_eq!(restart().await, (None, None));
}

#[tokio::test]
async fn a_release_past_the_disk_quota_is_refused_before_its_download() {
    let harness = Harness::new().await;
    let client = chunk_management::Client::new(harness.url.clone()).with_token("secret");
    let artifact = harness.valid();
    // The archive fits, but not beside its install.
    let store = release::Store::new(&harness.state(), Arc::new(Archives::default()), Some(artifact.size_bytes));
    let error = release::load(&client, &store, &artifact, &CancellationToken::new()).await.err().unwrap();
    assert!(error.to_string().contains("disk quota"), "{error}");
    assert!(fs::read_dir(harness.state().join("archives")).unwrap().next().is_none());

    let store = release::Store::new(&harness.state(), Arc::new(Archives::default()), Some(64 * artifact.size_bytes));
    release::load(&client, &store, &artifact, &CancellationToken::new()).await.unwrap().unwrap();
    assert!(harness.archive(&artifact.release_id).exists());
}

#[tokio::test]
async fn an_aot_cache_past_the_disk_quota_is_skipped_and_never_refuses_a_release() {
    let harness = Harness::new().await;
    let client = chunk_management::Client::new(harness.url.clone()).with_token("secret");
    let artifact = harness.valid();
    let quota = FileQuota { state: harness.state(), bytes: 4 * artifact.size_bytes };
    let caches = AotCaches::new(harness.state().join("aot"), Some(quota.clone()));
    let Some(Aot::Record(_)) = caches.plan("host", "boot", &artifact.release_id, "lobby", "java").await else {
        panic!("expected a recording");
    };
    let cache = vec![0; usize::try_from(quota.bytes).unwrap() + 1];
    let write = JvmAotWrite {
        boot: "boot".into(),
        offset: 0,
        size: cache.len() as u64,
        sha256: format!("{:x}", Sha256::digest(&cache)),
        data: cache[..1024].to_vec(),
        abandon: false,
    };
    let error = caches.write("host", "boot", write).await.unwrap_err();
    assert_eq!(error.code(), Code::Denied, "{}", error.message);
    assert!(fs::read_dir(harness.state().join("aot")).is_err(), "nothing of the cache is written");

    // Caches already past the quota, from before it shrank, don't count against a release.
    let kept = harness.state().join("aot").join(&artifact.release_id).join("lobby");
    fs::create_dir_all(&kept).unwrap();
    fs::write(kept.join("runtime"), &cache).unwrap();
    let store = release::Store::new(&harness.state(), Arc::new(Archives::default()), Some(quota.bytes));
    release::load(&client, &store, &artifact, &CancellationToken::new()).await.unwrap().unwrap();
    assert!(harness.archive(&artifact.release_id).exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_resumes_the_current_deployment_unchecked_unless_its_archive_is_gone() {
    let mut harness = Harness::new().await;
    harness.deploy("dep_a", harness.valid());
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();

    // Restarted, the core serves dep_a again without checking its install, which a check would have repaired.
    let installed = harness.state().join("releases").join(&harness.release.0);
    fs::write(installed.join("backend.wasm"), "tampered").unwrap();
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::Active).await;
    assert!(harness.serves("dep_a").await);
    assert!(chunk_build::verify_release(&installed).is_err());
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();

    // Without its archive, the release is downloaded and installed again first.
    fs::remove_file(harness.archive(&harness.release.0)).unwrap();
    let (stop, running) = harness.start();
    harness.expect(1, "dep_a", DeploymentState::InProgress).await;
    harness.expect(1, "dep_a", DeploymentState::Active).await;
    assert!(harness.archive(&harness.release.0).exists());
    assert_eq!(chunk_build::verify_release(&installed).unwrap().id, harness.release.0);
    stop.cancel();
    tokio::time::timeout(Duration::from_secs(30), running).await.unwrap().unwrap().unwrap();
}

mod assets;
mod launcher;
mod replication;
mod retirement;
mod runner_image;
mod status;
mod suspend;
mod telemetry;
