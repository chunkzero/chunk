//! The agent against a fake management and a stub core: a shell script that logs its starts and stops.

use bytes::Bytes;
use chunk_management::v1::{
    CellCore, CellEnforcement, CellServiceAttachResponse, CoreExitReason, CoreLimits, CoreReport, CoreSlot, CoreState,
    ReportCoresRequest,
};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use prost::Message;
use std::{
    collections::HashMap,
    convert::Infallible,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

type Body = BoxBody<Bytes, Infallible>;

const STUB: &str = r#"#!/bin/sh
trap 'echo "stop $CHUNK_ENVIRONMENT_ID" >> "$STUB_LOG"; exit 0' TERM
trap 'echo "hand over $CHUNK_ENVIRONMENT_ID" >> "$STUB_LOG"; exit 0' USR1
echo "start $CHUNK_ENVIRONMENT_ID $CHUNK_CORE_BIND $CHUNK_MEMORY_MIB $TOKIO_WORKER_THREADS $STUB_VERSION" >> "$STUB_LOG"
case "$STUB_MODE" in
  crash) exit 3 ;;
  grow) memory=$(head -c 67108864 /dev/zero | tr '\0' a) ;;
esac
while :; do sleep 0.05; done
"#;

struct Management {
    desired: watch::Sender<CellServiceAttachResponse>,
    reports: watch::Sender<ReportCoresRequest>,
}

struct Cell {
    management: Arc<Management>,
    directory: tempfile::TempDir,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Cell {
    async fn start(prepare: impl FnOnce(&Path)) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let stub = directory.path().join("core.sh");
        std::fs::write(&stub, STUB).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        prepare(&directory.path().join("cell"));
        let management = Arc::new(Management {
            desired: watch::Sender::new(CellServiceAttachResponse::default()),
            reports: watch::Sender::new(ReportCoresRequest::default()),
        });
        let config = chunk_cell::Config {
            management_url: serve(management.clone()).await,
            token: "cell-token".into(),
            state: directory.path().join("cell"),
            private_address: [127, 0, 0, 1].into(),
            core_program: stub,
            exec_program: env!("CARGO_BIN_EXE_chunk-cell").into(),
            cgroups: false,
            core_workers: 2,
            timing: chunk_cell::Timing {
                tick: Duration::from_millis(50),
                grace: Duration::from_secs(5),
                report: Duration::from_millis(100),
                backoff: Duration::from_millis(300),
                max_backoff: Duration::from_secs(2),
                stable: Duration::from_secs(30),
                disk: Duration::from_millis(100),
            },
        };
        let stop = CancellationToken::new();
        let task = tokio::spawn(chunk_cell::run(config, stop.clone()));
        Self { management, directory, stop, task }
    }

    fn desire(&self, cores: Vec<CellCore>) {
        self.management.desired.send_modify(|desired| {
            desired.revision += 1;
            desired.cores = cores;
        });
    }

    fn core(&self, environment: &str, port: u32, mode: &str) -> CellCore {
        let log = self.directory.path().join("log").display().to_string();
        let env = HashMap::from([("STUB_LOG".into(), log), ("STUB_MODE".into(), mode.into())]);
        CellCore {
            environment_id: environment.into(),
            environment_token: format!("token-{environment}"),
            running: true,
            slot: Some(CoreSlot { port, uid: 1000 + port }),
            limits: Some(CoreLimits { memory_mib: 16, ..CoreLimits::default() }),
            env,
            ..CellCore::default()
        }
    }

    fn log(&self) -> Vec<String> {
        let log = std::fs::read_to_string(self.directory.path().join("log")).unwrap_or_default();
        log.lines().map(str::to_owned).collect()
    }

    /// Waits until the stubs logged `count` starts.
    async fn started(&self, count: usize) {
        let started = async {
            while self.log().iter().filter(|line| line.starts_with("start")).count() < count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(20), started).await.expect("the cores started");
    }

    fn state(&self, environment: &str) -> PathBuf {
        self.directory.path().join("cell/cores").join(environment)
    }

    /// Waits for a report of the latest desired revision that satisfies `check`, and returns it.
    async fn report(&self, check: impl Fn(&ReportCoresRequest) -> bool) -> ReportCoresRequest {
        let revision = self.management.desired.borrow().revision;
        let mut reports = self.management.reports.subscribe();
        let waited = tokio::time::timeout(
            Duration::from_secs(20),
            reports.wait_for(|report| report.desired_revision == revision && check(report)),
        );
        let last = self.management.reports.borrow().clone();
        waited.await.unwrap_or_else(|_| panic!("no such report; the last was {last:?}")).unwrap().clone()
    }

    async fn stop(mut self) -> Vec<String> {
        self.stop.cancel();
        (&mut self.task).await.unwrap().unwrap();
        self.log()
    }
}

fn core<'a>(report: &'a ReportCoresRequest, environment: &str) -> Option<&'a CoreReport> {
    report.cores.iter().find(|core| core.environment_id == environment)
}

fn in_state(report: &ReportCoresRequest, environment: &str, state: CoreState) -> bool {
    core(report, environment).is_some_and(|core| core.state() == state)
}

#[tokio::test]
async fn the_agent_converges_to_the_desired_cores() {
    let cell = Cell::start(|state| {
        std::fs::create_dir_all(state.join("cores/stale")).unwrap();
        std::fs::create_dir_all(state.join("cores/asleep")).unwrap();
    })
    .await;
    let asleep = CellCore { running: false, ..cell.core("asleep", 7004, "run") };
    cell.desire(vec![cell.core("one", 7001, "run"), cell.core("two", 7002, "run"), asleep.clone()]);
    let report = cell
        .report(|report| {
            in_state(report, "one", CoreState::Running)
                && in_state(report, "two", CoreState::Running)
                && in_state(report, "asleep", CoreState::Stopped)
                && core(report, "stale").is_none()
        })
        .await;
    assert_eq!(report.enforcement(), CellEnforcement::Polling);
    let machine = report.machine.expect("the agent measures its machine");
    assert!(machine.cpus > 0 && machine.memory_total_bytes > 0, "{machine:?}");
    assert!(!cell.state("stale").exists(), "a core the cell doesn't hold keeps no state");
    assert!(cell.state("asleep").exists(), "a sleeping core keeps its state");
    assert!(cell.state("one").exists() && cell.state("two").exists());
    cell.started(2).await;

    // `one` changes and is replaced, `two` goes and `three` comes.
    let mut one = cell.core("one", 7001, "run");
    one.env.insert("STUB_VERSION".into(), "2".into());
    cell.desire(vec![one.clone(), cell.core("three", 7003, "run"), asleep.clone()]);
    cell.report(|report| {
        in_state(report, "one", CoreState::Running)
            && in_state(report, "three", CoreState::Running)
            && core(report, "two").is_none()
            && core(report, "one").is_some_and(|core| core.last_exit.is_some())
    })
    .await;
    assert!(!cell.state("two").exists());
    cell.started(4).await;

    // A new start replaces `three` though it was never desired stopped, as when the agent missed a sleep.
    cell.desire(vec![one, CellCore { start: 1, ..cell.core("three", 7003, "run") }, asleep]);
    cell.report(|report| {
        in_state(report, "three", CoreState::Running)
            && core(report, "three").is_some_and(|core| core.last_exit.is_some())
    })
    .await;
    cell.started(5).await;

    let log = cell.stop().await;
    let starts: Vec<_> = log.iter().filter(|line| line.starts_with("start")).cloned().collect();
    assert_eq!(starts.len(), 5, "{log:?}");
    assert!(starts.contains(&"start one 127.0.0.1:7001 16 2 ".to_owned()), "{log:?}");
    assert!(starts.contains(&"start one 127.0.0.1:7001 16 2 2".to_owned()), "{log:?}");
    // A replaced core and those left when the cell stops hand their JVMs over; removed and restarted ones stop them.
    for (line, count) in
        [("hand over one", 2), ("stop one", 0), ("stop two", 1), ("stop three", 1), ("hand over three", 1)]
    {
        assert_eq!(log.iter().filter(|logged| *logged == line).count(), count, "{line}: {log:?}");
    }
}

#[tokio::test]
async fn a_crashing_core_restarts_with_backoff() {
    let cell = Cell::start(|_| {}).await;
    cell.desire(vec![cell.core("crashy", 7001, "crash")]);
    let report = cell
        .report(|report| {
            in_state(report, "crashy", CoreState::Backoff)
                && core(report, "crashy").is_some_and(|core| core.failures >= 3)
        })
        .await;
    let exit = core(&report, "crashy").unwrap().last_exit.unwrap();
    assert_eq!((exit.code, exit.reason()), (Some(3), CoreExitReason::Crashed));
    // 300, 600 and 1200 ms apart: at the agent's 50 ms tick, a core restarted without backoff would start dozens of
    // times by now.
    let starts = cell.stop().await.len();
    assert!((3..=5).contains(&starts), "{starts} starts");
}

#[tokio::test]
async fn a_core_past_its_memory_limit_is_killed_when_polling() {
    let cell = Cell::start(|_| {}).await;
    cell.desire(vec![cell.core("hungry", 7001, "grow")]);
    let report = cell
        .report(|report| core(report, "hungry").is_some_and(|core| core.last_exit.is_some() && core.failures >= 1))
        .await;
    let exit = core(&report, "hungry").unwrap().last_exit.unwrap();
    assert_eq!((exit.signal, exit.reason()), (Some(9), CoreExitReason::Memory));
    cell.stop().await;
}

async fn handle(
    management: Arc<Management>,
    request: hyper::Request<Incoming>,
) -> Result<hyper::Response<Body>, Infallible> {
    assert_eq!(request.headers()["authorization"], "Bearer cell-token");
    let path = request.uri().path().to_owned();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    Ok(match path.as_str() {
        "/chunk.management.v1.CellService/Attach" => {
            let (sender, receiver) = mpsc::channel(4);
            let mut desired = management.desired.subscribe();
            tokio::spawn(async move {
                // Management answers once it knows the cell's cores.
                if desired.wait_for(|desired| desired.revision > 0).await.is_err() {
                    return;
                }
                loop {
                    let message = desired.borrow_and_update().encode_to_vec();
                    let mut frame = vec![0];
                    frame.extend_from_slice(&u32::try_from(message.len()).unwrap().to_be_bytes());
                    frame.extend_from_slice(&message);
                    if sender.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err()
                        || desired.changed().await.is_err()
                    {
                        return;
                    }
                }
            });
            let body = StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(receiver)).boxed();
            hyper::Response::builder().header("content-type", "application/connect+proto").body(body).unwrap()
        }
        "/chunk.management.v1.CellService/ReportCores" => {
            management.reports.send_replace(ReportCoresRequest::decode(body).unwrap());
            hyper::Response::builder()
                .header("content-type", "application/proto")
                .body(Full::default().boxed())
                .unwrap()
        }
        _ => hyper::Response::builder().status(404).body(Full::default().boxed()).unwrap(),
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
