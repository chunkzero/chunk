use std::time::Duration;

use bytes::Bytes;
use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Cancel, Class, Event, Invoke, Load, Outcome, Reason, Reply, attach_request,
    attach_response::Message, event::Kind, outcome::Result as Ended, runner_client::RunnerClient,
};
use sha2::{Digest, Sha256};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Code, Streaming};

use crate::{Config, Runner, credential};

const KEY: &[u8] = b"runner key";

/// A guest that takes its function name and arguments, sends `read` with `{}` and returns the reply. `tag` changes the module's bytes.
fn module(tag: &str) -> Vec<u8> {
    wat::parse_str(format!(
        r#"(module
            (import "chunk" "call" (func $call (param i32 i32 i32 i32 i32 i32) (result f64)))
            (import "chunk" "output" (func $output (param i32 i32) (result f64)))
            (import "chunk" "read" (func $read (param i32 i32) (result f64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "read")
            (data (i32.const 16) "{{}}")
            (data (i32.const 32) "{tag}")
            (func (export "chunk_invoke") (result f64)
                (drop (call $read (i32.const 2048) (i32.const 1024)))
                (drop (call $read (i32.const 2048) (i32.const 1024)))
                (drop (call $output (i32.const 1024)
                    (i32.trunc_f64_s (call $call (i32.const 0) (i32.const 4) (i32.const 16) (i32.const 2)
                        (i32.const 1024) (i32.const 1024)))))
                (f64.const 0)))"#
    ))
    .expect("valid module")
}

/// A guest that runs until its deadline.
fn spinning() -> Vec<u8> {
    wat::parse_str(
        r#"(module
            (import "chunk" "call" (func $call (param i32 i32 i32 i32 i32 i32) (result f64)))
            (import "chunk" "output" (func $output (param i32 i32) (result f64)))
            (import "chunk" "read" (func $read (param i32 i32) (result f64)))
            (memory (export "memory") 1)
            (func (export "chunk_invoke") (result f64)
                (loop $spin (br $spin))
                (f64.const 0)))"#,
    )
    .expect("valid module")
}

fn hash(wasm: &[u8]) -> Vec<u8> {
    Sha256::digest(wasm).to_vec()
}

struct Served {
    runner: std::sync::Arc<Runner>,
    address: std::net::SocketAddr,
    stop: CancellationToken,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

async fn serve(config: Config) -> Served {
    let runner = std::sync::Arc::new(Runner::new(config).unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stop = CancellationToken::new();
    let (serving, token) = (runner.clone(), stop.clone());
    tokio::spawn(async move { serving.serve(listener, token).await });
    Served { runner, address, stop }
}

struct Core {
    requests: mpsc::UnboundedSender<AttachRequest>,
    responses: Streaming<AttachResponse>,
}

impl Core {
    async fn attach(served: &Served, credential: &str) -> Result<Self, tonic::Status> {
        let mut client = RunnerClient::connect(format!("http://{}", served.address)).await.unwrap();
        let (requests, receiver) = mpsc::unbounded_channel();
        let mut request = tonic::Request::new(UnboundedReceiverStream::new(receiver));
        request.metadata_mut().insert("authorization", format!("Bearer {credential}").parse().unwrap());
        let responses = client.attach(request).await?.into_inner();
        Ok(Self { requests, responses })
    }

    fn send(&self, message: attach_request::Message) {
        self.requests.send(AttachRequest { message: Some(message) }).unwrap();
    }

    fn invoke(&self, invocation: u64, wasm: &[u8]) {
        self.invoke_as(invocation, wasm, Class::Transaction);
    }

    fn invoke_as(&self, invocation: u64, wasm: &[u8], class: Class) {
        self.send(attach_request::Message::Invoke(Invoke {
            invocation,
            module: hash(wasm),
            function: "f".into(),
            arguments: b"{}".to_vec(),
            timestamp: 0,
            seed: 0,
            timeout_ms: 5_000,
            class: class.into(),
        }));
    }

    fn reply(&self, invocation: u64, sequence: u64, body: &'static [u8]) {
        let reply = Reply { invocation, sequence, rejected: false, body: Bytes::from_static(body) };
        self.send(attach_request::Message::Reply(reply));
    }

    async fn load(&mut self, wasm: &[u8]) -> String {
        self.send(attach_request::Message::Load(Load { module: hash(wasm), wasm: wasm.to_vec().into() }));
        match self.next().await {
            Message::Loaded(loaded) => loaded.error,
            other => panic!("expected Loaded, got {other:?}"),
        }
    }

    async fn next(&mut self) -> Message {
        let response = tokio::time::timeout(Duration::from_secs(10), self.responses.message()).await;
        response.expect("a response in time").unwrap().unwrap().message.unwrap()
    }

    async fn outcome(&mut self) -> Outcome {
        match self.next().await {
            Message::Outcome(outcome) => outcome,
            other => panic!("expected an outcome, got {other:?}"),
        }
    }

    /// Waits for `invocation`'s `read` call, past its `Started` event, returning the call's sequence.
    async fn call(&mut self, invocation: u64) -> u64 {
        loop {
            match self.next().await {
                Message::Event(Event { invocation: from, kind: Some(Kind::Started(_)), .. }) if from == invocation => {}
                Message::Event(Event { invocation: from, sequence, kind: Some(Kind::Call(call)) })
                    if from == invocation =>
                {
                    assert_eq!((call.op.as_str(), call.request.as_slice()), ("read", b"{}".as_slice()));
                    return sequence;
                }
                other => panic!("expected invocation {invocation}'s call, got {other:?}"),
            }
        }
    }

    /// Reads past the stream's responses to the error that ends it.
    async fn ended(&mut self) -> tonic::Status {
        loop {
            let response = tokio::time::timeout(Duration::from_secs(10), self.responses.message()).await;
            match response.expect("a response in time") {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the stream ended without an error"),
                Err(status) => return status,
            }
        }
    }

    async fn quiet(&mut self) {
        let next = tokio::time::timeout(Duration::from_millis(200), self.responses.message()).await;
        assert!(next.is_err(), "unexpected response {next:?}");
    }
}

fn failure(outcome: &Outcome) -> Reason {
    match &outcome.result {
        Some(Ended::Failure(failure)) => failure.reason(),
        other => panic!("expected a failure, got {other:?}"),
    }
}

async fn eventually(mut condition: impl FnMut() -> bool) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition never held");
}

#[tokio::test]
async fn a_stream_runs_only_the_modules_it_loaded_and_forwards_their_calls() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let wasm = module("a");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();

    core.invoke(1, &wasm);
    assert_eq!(failure(&core.outcome().await), Reason::ModuleMissing);
    let mut tampered = wasm.clone();
    tampered.push(0);
    core.send(attach_request::Message::Load(Load { module: hash(&wasm), wasm: tampered.into() }));
    assert!(matches!(core.next().await, Message::Loaded(loaded) if !loaded.error.is_empty()));
    assert_eq!(core.load(&wasm).await, "");

    core.invoke(2, &wasm);
    let sequence = core.call(2).await;
    assert_eq!(sequence, 2);
    core.reply(2, sequence, b"42");
    let outcome = core.outcome().await;
    assert_eq!((outcome.invocation, outcome.events, outcome.result), (2, 2, Some(Ended::Output(b"42".to_vec()))));

    // The runner holds the compiled module, but another stream must still load it to run it.
    let mut other = Core::attach(&served, &credential(KEY, "env/b")).await.unwrap();
    other.invoke(1, &wasm);
    assert_eq!(failure(&other.outcome().await), Reason::ModuleMissing);
    assert_eq!(other.load(&wasm).await, "");
    other.invoke(2, &wasm);
    other.call(2).await;
}

#[tokio::test]
async fn credentials_name_their_environment_under_the_runner_key() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let forged = credential(b"another key", "env/a");
    let renamed = credential(KEY, "env/a").replace("env/a", "env/b");
    for presented in [forged.as_str(), renamed.as_str(), "runner/v1/"] {
        let refused = Core::attach(&served, presented).await.err().expect("refused");
        assert_eq!(refused.code(), Code::Unauthenticated);
    }
}

#[tokio::test]
async fn an_environment_runs_within_its_instances_while_others_keep_running() {
    let mut config = Config::new(KEY.to_vec());
    config.instances_per_environment = 1;
    let served = serve(config).await;
    let wasm = module("limits");
    let mut busy = Core::attach(&served, &credential(KEY, "env/busy")).await.unwrap();
    let mut also_busy = Core::attach(&served, &credential(KEY, "env/busy")).await.unwrap();
    let mut other = Core::attach(&served, &credential(KEY, "env/other")).await.unwrap();
    for core in [&mut busy, &mut also_busy, &mut other] {
        assert_eq!(core.load(&wasm).await, "");
    }

    busy.invoke(1, &wasm);
    let held = busy.call(1).await;
    // The environment's second stream shares its one instance, so its invocation waits.
    also_busy.invoke(1, &wasm);
    also_busy.quiet().await;
    other.invoke(1, &wasm);
    let sequence = other.call(1).await;
    assert_eq!(served.runner.live(), 2);
    other.reply(1, sequence, b"1");
    assert!(matches!(other.outcome().await.result, Some(Ended::Output(_))));

    busy.reply(1, held, b"2");
    assert!(matches!(busy.outcome().await.result, Some(Ended::Output(_))));
    let sequence = also_busy.call(1).await;
    also_busy.reply(1, sequence, b"3");
    assert!(matches!(also_busy.outcome().await.result, Some(Ended::Output(_))));
}

#[tokio::test]
async fn actions_waiting_on_their_core_hold_back_neither_queries_nor_the_cpu() {
    let mut config = Config::new(KEY.to_vec());
    config.instances_per_environment = 1;
    config.running = 1;
    let served = serve(config).await;
    let wasm = module("classes");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    assert_eq!(core.load(&wasm).await, "");

    core.invoke_as(1, &wasm, Class::Action);
    let action = core.call(1).await;
    // The environment's one action slot is held, but its parked action gave up the runner's one running slot.
    core.invoke_as(2, &wasm, Class::Action);
    core.invoke(3, &wasm);
    let query = core.call(3).await;
    core.reply(3, query, b"3");
    assert_eq!(core.outcome().await.invocation, 3);
    core.quiet().await;

    core.reply(1, action, b"1");
    // The second action takes the slot the first frees.
    while !matches!(core.next().await, Message::Event(Event { invocation: 2, kind: Some(Kind::Call(_)), .. })) {}
}

#[tokio::test]
async fn parked_actions_and_busy_guests_elsewhere_leave_a_query_room_to_run() {
    let mut config = Config::new(KEY.to_vec());
    // Actions may hold one of the three.
    config.instances = 3;
    config.running = 1;
    let served = serve(config).await;
    let (wasm, spin) = (module("elsewhere"), spinning());
    let mut parked = Core::attach(&served, &credential(KEY, "env/parked")).await.unwrap();
    let mut waiting = Core::attach(&served, &credential(KEY, "env/waiting")).await.unwrap();
    let mut busy = Core::attach(&served, &credential(KEY, "env/busy")).await.unwrap();
    let mut query = Core::attach(&served, &credential(KEY, "env/query")).await.unwrap();
    for core in [&mut parked, &mut waiting, &mut query] {
        assert_eq!(core.load(&wasm).await, "");
    }
    assert_eq!(busy.load(&spin).await, "");

    parked.invoke_as(1, &wasm, Class::Action);
    parked.call(1).await;
    waiting.invoke_as(1, &wasm, Class::Action);
    waiting.quiet().await;
    busy.invoke(1, &spin);
    assert!(matches!(busy.next().await, Message::Event(Event { kind: Some(Kind::Started(_)), .. })));
    query.invoke(1, &wasm);
    let sequence = query.call(1).await;
    query.reply(1, sequence, b"1");
    assert!(matches!(query.outcome().await.result, Some(Ended::Output(_))));
    assert_eq!(served.runner.live(), 2);
}

#[tokio::test]
async fn cancelling_an_invocation_or_closing_its_stream_frees_its_instance() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let wasm = module("cancel");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    assert_eq!(core.load(&wasm).await, "");

    core.invoke(1, &wasm);
    core.call(1).await;
    assert_eq!(served.runner.live(), 1);
    core.send(attach_request::Message::Cancel(Cancel { invocation: 1 }));
    eventually(|| served.runner.live() == 0).await;
    core.quiet().await;

    core.invoke(2, &wasm);
    core.call(2).await;
    drop(core);
    eventually(|| served.runner.live() == 0).await;
}

#[tokio::test]
async fn invocations_past_their_deadline_fail() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let wasm = module("deadline");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    assert_eq!(core.load(&wasm).await, "");
    core.send(attach_request::Message::Invoke(Invoke {
        invocation: 1,
        module: hash(&wasm),
        function: "f".into(),
        arguments: b"{}".to_vec(),
        timestamp: 0,
        seed: 0,
        timeout_ms: 100,
        class: Class::Transaction.into(),
    }));
    core.call(1).await;
    let outcome = core.outcome().await;
    assert_eq!((failure(&outcome), outcome.events), (Reason::Deadline, 2));
    assert_eq!(served.runner.live(), 0);
}

#[tokio::test]
async fn an_environment_opens_at_most_its_streams() {
    let mut config = Config::new(KEY.to_vec());
    config.streams_per_environment = 1;
    let served = serve(config).await;
    let first = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    let refused = Core::attach(&served, &credential(KEY, "env/a")).await.err().expect("refused");
    assert_eq!(refused.code(), Code::ResourceExhausted);
    Core::attach(&served, &credential(KEY, "env/b")).await.unwrap();
    drop(first);
    for _ in 0..200 {
        if Core::attach(&served, &credential(KEY, "env/a")).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the closed stream's slot never freed");
}

#[tokio::test]
async fn a_stream_that_stops_reading_responses_is_closed() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let wasm = module("flood");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    // Each refusal queues a response, and this core reads none until all are sent.
    for invocation in 1..=100_000 {
        core.invoke(invocation, &wasm);
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(core.ended().await.code(), Code::ResourceExhausted);
}

#[tokio::test]
async fn an_invocation_id_not_above_every_earlier_one_ends_the_stream() {
    let served = serve(Config::new(KEY.to_vec())).await;
    let wasm = module("order");

    let mut reused = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    assert_eq!(reused.load(&wasm).await, "");
    reused.invoke(2, &wasm);
    reused.call(2).await;
    reused.send(attach_request::Message::Cancel(Cancel { invocation: 2 }));
    reused.invoke(2, &wasm);
    assert_eq!(reused.ended().await.code(), Code::InvalidArgument);

    let mut lower = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    lower.invoke(2, &wasm);
    assert_eq!(failure(&lower.outcome().await), Reason::ModuleMissing);
    lower.invoke(1, &wasm);
    assert_eq!(lower.ended().await.code(), Code::InvalidArgument);
    eventually(|| served.runner.live() == 0).await;
}

/// Whether the runner closes `connection` within `within`, reading past anything it sent first.
async fn closes(mut connection: tokio::net::TcpStream, within: Duration) -> bool {
    use tokio::io::AsyncReadExt;
    let mut buffer = [0; 1024];
    let read = async { while let Ok(1..) = connection.read(&mut buffer).await {} };
    tokio::time::timeout(within, read).await.is_ok()
}

#[tokio::test]
async fn connections_past_the_cap_or_without_a_stream_are_closed() {
    let mut config = Config::new(KEY.to_vec());
    config.connections = 1;
    config.idle_connection_timeout = Duration::from_millis(300);
    let served = serve(config).await;
    let wasm = module("connections");

    let idle = tokio::net::TcpStream::connect(served.address).await.unwrap();
    assert!(closes(idle, Duration::from_secs(5)).await);

    let mut core = loop {
        if let Ok(core) = Core::attach(&served, &credential(KEY, "env/a")).await {
            break core;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let extra = tokio::net::TcpStream::connect(served.address).await.unwrap();
    assert!(closes(extra, Duration::from_millis(200)).await);
    // An attached stream keeps its connection open past the idle timeout.
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(core.load(&wasm).await, "");
}

#[tokio::test]
async fn a_connection_without_a_stream_is_closed_even_while_its_peer_reads_nothing() {
    use tokio::io::AsyncWriteExt;
    let mut config = Config::new(KEY.to_vec());
    config.connections = 1;
    config.idle_connection_timeout = Duration::from_millis(300);
    let served = serve(config).await;

    // The peer pings without reading the pongs, so the runner's writes to it block and it stops reading.
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    let mut peer = socket.connect(served.address).await.unwrap();
    let flood = tokio::spawn(async move {
        let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\0\0\0\x04\0\0\0\0\0";
        let pings = [0, 0, 8, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0].repeat(1024);
        let _ = peer.write_all(preface).await;
        while peer.write_all(&pings).await.is_ok() {}
    });

    let attached = async {
        while Core::attach(&served, &credential(KEY, "env/a")).await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(3), attached).await.expect("the peer's connection slot is released");
    flood.abort();
}

#[tokio::test]
async fn an_invocation_sent_once_the_previous_outcome_arrives_is_admitted() {
    let mut config = Config::new(KEY.to_vec());
    config.invocations_per_stream = 1;
    let served = serve(config).await;
    let wasm = module("admission");
    let mut core = Core::attach(&served, &credential(KEY, "env/a")).await.unwrap();
    assert_eq!(core.load(&wasm).await, "");
    for invocation in 1..=50 {
        core.invoke(invocation, &wasm);
        let sequence = core.call(invocation).await;
        core.reply(invocation, sequence, b"1");
        let outcome = core.outcome().await;
        assert_eq!((outcome.invocation, outcome.result), (invocation, Some(Ended::Output(b"1".to_vec()))));
    }
}
