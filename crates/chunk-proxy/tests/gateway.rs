//! The gateway between a fake management service, whose route stream and wake outcomes the test drives, and players.

use std::{
    convert::Infallible,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use chunk_management::v1::{
    HttpRoute, Route, SleepingPingMode, WakeOutcome, WakeReason, WakeRequest, WakeResponse, WatchRoutesRequest,
    WatchRoutesResponse,
};
use chunk_protocol::{
    Decode, Encode, McString, Packet, Uuid, VarInt, decode_packet, encode_packet,
    versions::v26_4::{Handshake, LoginAcknowledged, LoginStart, LoginSuccess, StatusRequest, StatusResponse},
};
use chunk_proxy::gateway::{Config, Gateway};
use http_body_util::{BodyExt, Full, StreamBody, combinators::BoxBody};
use hyper::body::{Frame, Incoming};
use prost::Message;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
};

/// One `WatchRoutes` response in progress; dropping it ends the stream.
struct RouteStream(mpsc::Sender<Result<Frame<Bytes>, Infallible>>);

impl RouteStream {
    async fn send(&self, routes: Vec<Route>) {
        let update = WatchRoutesResponse { reset: true, routes, ..Default::default() };
        let mut frame = vec![0];
        frame.extend_from_slice(&u32::try_from(update.encoded_len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&update.encode_to_vec());
        self.0.send(Ok(Frame::data(frame.into()))).await.unwrap();
    }
}

/// What the fake management service saw.
#[derive(Default)]
struct Seen {
    watches: Vec<WatchRoutesRequest>,
    wakes: Vec<WakeRequest>,
}

struct Management {
    streams: mpsc::UnboundedSender<RouteStream>,
    seen: Mutex<Seen>,
}

async fn call(
    management: Arc<Management>,
    request: hyper::Request<Incoming>,
) -> hyper::Response<BoxBody<Bytes, Infallible>> {
    assert_eq!(request.headers()["authorization"], "Bearer gateway-token");
    let path = request.uri().path().to_owned();
    let body = request.into_body().collect().await.unwrap().to_bytes();
    let response = hyper::Response::builder();
    if path.ends_with("/Wake") {
        management.seen.lock().unwrap().wakes.push(WakeRequest::decode(body).unwrap());
        let body = WakeResponse { outcome: WakeOutcome::Waking.into() }.encode_to_vec();
        return response.header("content-type", "application/proto").body(Full::from(body).boxed()).unwrap();
    }
    assert!(path.ends_with("/WatchRoutes"), "{path}");
    management.seen.lock().unwrap().watches.push(WatchRoutesRequest::decode(&body[5..]).unwrap());
    let (sender, receiver) = mpsc::channel(1);
    _ = management.streams.send(RouteStream(sender));
    let body = StreamBody::new(tokio_stream::wrappers::ReceiverStream::new(receiver)).boxed();
    response.header("content-type", "application/connect+proto").body(body).unwrap()
}

async fn serve(management: Arc<Management>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let management = management.clone();
            let service = hyper::service::service_fn(move |request| {
                let management = management.clone();
                async move { Ok::<_, Infallible>(call(management, request).await) }
            });
            let io = hyper_util::rt::TokioIo::new(stream);
            tokio::spawn(hyper::server::conn::http1::Builder::new().serve_connection(io, service));
        }
    });
    format!("http://{address}")
}

struct Harness {
    address: SocketAddr,
    health: SocketAddr,
    http: SocketAddr,
    management: Arc<Management>,
    streams: mpsc::UnboundedReceiver<RouteStream>,
    drain: chunk_proxy::Drain,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Harness {
    async fn start() -> Self {
        let (streams, receiver) = mpsc::unbounded_channel();
        let management = Arc::new(Management { streams, seen: Mutex::default() });
        let config = Config {
            bind: "127.0.0.1:0".parse().unwrap(),
            health_bind: Some("127.0.0.1:0".parse().unwrap()),
            management_url: serve(management.clone()).await,
            token: "gateway-token".into(),
            id: "gateway-1".into(),
            proxy: chunk_proxy::Config {
                offline_logins: true,
                compression_threshold: None,
                http_bind: Some("127.0.0.1:0".parse().unwrap()),
                ..Default::default()
            },
        };
        let gateway = Gateway::bind(config).await.unwrap();
        let (address, health) = (gateway.local_addr().unwrap(), gateway.health_addr().unwrap().unwrap());
        let http = gateway.http_addr().unwrap().unwrap();
        let drain = gateway.drain();
        let task = tokio::spawn(gateway.run());
        Self { address, health, http, management, streams: receiver, drain, task }
    }

    async fn stream(&mut self) -> RouteStream {
        tokio::time::timeout(Duration::from_secs(5), self.streams.recv()).await.unwrap().unwrap()
    }

    /// The HTTP status `GET /ready` answers with.
    async fn ready(&self) -> u16 {
        request(self.health, "GET /ready", "gateway").await
    }

    async fn connect(&self, host: &str, intent: i32) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let handshake = Handshake {
            protocol_version: VarInt(779),
            server_address: McString::new(host).unwrap(),
            server_port: 25565,
            next_state: VarInt(intent),
        };
        write(&mut stream, &handshake).await;
        stream
    }

    /// The status the gateway answers for `host`, or None if it closes the connection unanswered.
    async fn status(&self, host: &str) -> Option<Value> {
        let mut stream = self.connect(host, 1).await;
        write(&mut stream, &StatusRequest {}).await;
        let response = decode_packet::<StatusResponse>(&read(&mut stream).await?).unwrap();
        Some(serde_json::from_str(response.json.as_str()).unwrap())
    }
}

/// The status of the answer to a request for `line`'s method and path at `host`.
async fn request(address: SocketAddr, line: &str, host: &str) -> u16 {
    let mut stream = TcpStream::connect(address).await.unwrap();
    let request = format!("{line} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).await.unwrap();
    response[9..12].parse().unwrap()
}

async fn write<P: Packet + Encode>(stream: &mut TcpStream, packet: &P) {
    stream.write_all(&encode_packet(packet).unwrap()).await.unwrap();
}

/// One uncompressed frame's packet ID and payload, or None once the stream closes.
async fn read(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut length = Vec::new();
    loop {
        let byte = stream.read_u8().await.ok()?;
        length.push(byte);
        if byte < 0x80 {
            break;
        }
    }
    let length = usize::try_from(VarInt::decode(&mut &length[..]).unwrap().0).unwrap();
    let mut frame = vec![0; length];
    stream.read_exact(&mut frame).await.unwrap();
    Some(frame)
}

fn asleep(hostname: &str, ping: SleepingPingMode, status: &Value) -> Route {
    Route {
        hostname: hostname.into(),
        environment_id: "env_test".into(),
        asleep: true,
        sleeping_ping: ping.into(),
        cached_status_json: status.to_string(),
        credential: "machine/v1/env_test/gateway/gateway-1/mac".into(),
        ..Default::default()
    }
}

#[tokio::test]
async fn routes_by_hostname_answers_sleeping_pings_from_the_reported_status_and_drains_on_stop() {
    let mut harness = Harness::start().await;
    let stream = harness.stream().await;
    assert_eq!(harness.ready().await, 503, "no routes yet");
    assert!(chunk_proxy::gateway::check(harness.health).await.is_err());
    let reported = json!({ "players": { "max": 20, "online": 3, "sample": [] }, "description": { "text": "Lobby" } });
    stream.send(vec![asleep("play.example.com", SleepingPingMode::Cache, &reported)]).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while harness.ready().await != 200 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ready once routes load");
    chunk_proxy::gateway::check(harness.health).await.unwrap();
    assert_eq!(harness.management.seen.lock().unwrap().watches[0].gateway_id, "gateway-1");

    let status = harness.status("Play.Example.com.:25565").await.unwrap();
    assert_eq!(status["players"], json!({ "max": 20, "online": 0 }));
    assert_eq!(status["description"]["text"], "Lobby");
    assert!(harness.status("unknown.example.com").await.is_none(), "an unknown hostname is closed unanswered");
    assert!(harness.management.seen.lock().unwrap().wakes.is_empty(), "a cached ping wakes nothing");

    harness.drain.start();
    let stopped = tokio::time::timeout(Duration::from_secs(5), harness.task).await.expect("drained");
    stopped.unwrap().unwrap();
}

#[tokio::test]
async fn wakes_a_sleeping_environment_for_an_authenticated_login() {
    let mut harness = Harness::start().await;
    let stream = harness.stream().await;
    stream.send(vec![asleep("play.example.com", SleepingPingMode::Cache, &json!({}))]).await;
    while harness.ready().await != 200 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut player = harness.connect("play.example.com", 2).await;
    write(&mut player, &LoginStart { username: McString::new("Alex").unwrap(), player_uuid: Uuid([0; 16]) }).await;
    decode_packet::<LoginSuccess>(&read(&mut player).await.unwrap()).unwrap();
    write(&mut player, &LoginAcknowledged).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while harness.management.seen.lock().unwrap().wakes.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a wake");
    let wake = harness.management.seen.lock().unwrap().wakes[0].clone();
    assert_eq!((wake.environment_id.as_str(), wake.reason()), ("env_test", WakeReason::Login));
    harness.task.abort();
}

#[tokio::test]
async fn wakes_a_sleeping_environment_only_for_requests_its_routes_answer() {
    let mut harness = Harness::start().await;
    let stream = harness.stream().await;
    let route = HttpRoute { name: "vote".into(), method: "POST".into(), path: "/vote/:site".into() };
    let environment = asleep("play.example.com", SleepingPingMode::Cache, &json!({}));
    stream.send(vec![Route { http_routes: vec![route], ..environment }]).await;
    while harness.ready().await != 200 {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    for (line, host, status) in [
        ("GET /.env", "play.example.com", 404),
        ("GET /vote/a", "play.example.com", 405),
        ("POST /vote/a", "other.example.com", 404),
    ] {
        assert_eq!(request(harness.http, line, host).await, status, "{line}");
    }
    assert!(harness.management.seen.lock().unwrap().wakes.is_empty());

    let waiting = tokio::spawn(request(harness.http, "POST /vote/a", "Play.example.com:443"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while harness.management.seen.lock().unwrap().wakes.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a wake");
    assert_eq!(harness.management.seen.lock().unwrap().wakes[0].reason(), WakeReason::Http);
    assert!(!waiting.is_finished(), "the request waits for core");
    waiting.abort();
    harness.task.abort();
}

/// Runs the real process, since the signals are its interface.
#[cfg(unix)]
#[tokio::test]
async fn sigterm_drains_the_process_which_exits_successfully_once_empty() {
    let (streams, mut receiver) = mpsc::unbounded_channel();
    let management = serve(Arc::new(Management { streams, seen: Mutex::default() })).await;
    let free = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let (address, health) = (free(), free());
    let mut gateway = tokio::process::Command::new(env!("CARGO_BIN_EXE_chunk-gateway"))
        .env("CHUNK_MANAGEMENT_URL", management)
        .env("CHUNK_GATEWAY_TOKEN", "gateway-token")
        .env("CHUNK_GATEWAY_ID", "gateway-1")
        .env("CHUNK_BIND", address.to_string())
        .env("CHUNK_HEALTH_BIND", health.to_string())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stream = tokio::time::timeout(Duration::from_secs(10), receiver.recv()).await.unwrap().unwrap();
    stream.send(vec![asleep("play.example.com", SleepingPingMode::Cache, &json!({}))]).await;
    let ready = async { while chunk_proxy::gateway::check(health).await.is_err() {} };
    tokio::time::timeout(Duration::from_secs(10), ready).await.unwrap();

    // A login that has yet to finish keeps the process up, with nothing listening for players.
    let mut player = TcpStream::connect(address).await.unwrap();
    player.write_all(&[1]).await.unwrap();
    let terminate = || {
        let pid = gateway.id().unwrap().to_string();
        assert!(std::process::Command::new("kill").args(["-TERM", &pid]).status().unwrap().success());
    };
    terminate();
    let closed = async { while TcpStream::connect(address).await.is_ok() {} };
    tokio::time::timeout(Duration::from_secs(5), closed).await.unwrap();
    assert!(chunk_proxy::gateway::check(health).await.is_err());
    // A second one doesn't end the process at once either.
    terminate();
    drop(player);
    let status = tokio::time::timeout(Duration::from_secs(15), gateway.wait()).await.unwrap().unwrap();
    assert_eq!(status.code(), Some(0));
}
