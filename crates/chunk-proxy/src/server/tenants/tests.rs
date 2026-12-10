mod fake;

use std::{io, net::SocketAddr, num::NonZeroUsize, sync::Arc, time::Duration};

use chunk_protocol::{
    McString, VarInt, decode_packet,
    versions::v26_2::{Handshake, LoginDisconnect, PlayKeepAlive, PlayTransfer, StatusRequest, StatusResponse},
};
use tokio::{net::TcpStream, task::JoinHandle};
use tokio_util::sync::CancellationToken;

use super::Tenants;
use crate::{
    Config, Limits, RouteTable, StaticRoutes,
    server::{Drain, Proxy, transport::Transport},
};
use fake::{Client, Environment};

struct Gateway {
    address: SocketAddr,
    drain: Drain,
    stop: CancellationToken,
    running: JoinHandle<io::Result<()>>,
}

impl Gateway {
    async fn start(routes: RouteTable) -> Self {
        let config = Config {
            routes: Some(Arc::new(StaticRoutes::new(routes))),
            offline_logins: true,
            compression_threshold: None,
            ..Config::default()
        };
        let proxy = Proxy::bind("127.0.0.1:0".parse().unwrap(), config).await.unwrap();
        let (address, drain, stop) = (proxy.local_addr().unwrap(), proxy.drain(), CancellationToken::new());
        let stopped = stop.clone();
        let running = tokio::spawn(proxy.run(async move {
            stopped.cancelled().await;
            Ok(())
        }));
        Self { address, drain, stop, running }
    }

    /// The server-list message the gateway answers for `host`.
    async fn motd(&self, host: &str) -> String {
        let mut status = self.status(host).await;
        let response = decode_packet::<StatusResponse>(&status.read_frame(65536).await.unwrap()).unwrap();
        let json: serde_json::Value = serde_json::from_str(response.json.as_str()).unwrap();
        json["description"]["text"].as_str().unwrap().to_owned()
    }

    /// A status request to `host`, whose response is yet to be read.
    async fn status(&self, host: &str) -> Transport<TcpStream> {
        let mut transport = Transport::new(TcpStream::connect(self.address).await.unwrap());
        let handshake = Handshake {
            protocol_version: VarInt(776),
            server_address: McString::new(host).unwrap(),
            server_port: self.address.port(),
            next_state: VarInt(1),
        };
        transport.write_packet(&handshake).await.unwrap();
        transport.write_packet(&StatusRequest {}).await.unwrap();
        transport
    }

    /// The reason the gateway refuses `username`'s login to `host` with.
    async fn refusal(&self, host: &str, username: &str) -> String {
        let mut login = Client::start(self.address, host, username).await;
        let disconnect = decode_packet::<LoginDisconnect>(&login.read_frame(65536).await.unwrap()).unwrap();
        let json: serde_json::Value = serde_json::from_str(disconnect.reason.as_str()).unwrap();
        json["text"].as_str().unwrap().to_owned()
    }

    async fn stop(self) {
        self.stop.cancel();
        tokio::time::timeout(Duration::from_secs(30), self.running).await.unwrap().unwrap().unwrap();
    }
}

fn two(a: &Environment, b: &Environment, limits: Option<Limits>) -> RouteTable {
    RouteTable::new([("a.example".into(), a.route(limits)), ("b.example".into(), b.route(None))])
}

/// Waits until `transport`'s peer closes it.
async fn closed(transport: &mut Transport<TcpStream>) {
    let read = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Err(error) = transport.read_frame(65536).await {
                return error;
            }
        }
    });
    let error = read.await.expect("the connection stayed open");
    assert!(matches!(error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_hostname_reaches_its_own_environments_core_with_that_environments_credential() {
    let (a, b) = (Environment::start("a").await, Environment::start("b").await);
    let gateway = Gateway::start(two(&a, &b, None)).await;
    assert_eq!((gateway.motd("A.example.").await, gateway.motd("b.example").await), ("a".into(), "b".into()));

    let (alex, _alex_jvm) = Client::join(gateway.address, "a.example", "Alex", &a).await;
    let (sam, _sam_jvm) = Client::join(gateway.address, "b.example", "Sam", &b).await;
    let uuid = |client: &Client| uuid::Uuid::from_bytes(client.profile.uuid.0).to_string();
    assert_eq!(a.seen(|seen| seen.logins.clone()), [uuid(&alex)]);
    assert_eq!(b.seen(|seen| seen.logins.clone()), [uuid(&sam)]);
    assert_eq!(gateway.refusal("c.example", "Kim").await, "Unknown server address.");
    gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_tenant_closes_and_tells_its_core_this_gateway_is_leaving() {
    let a = Environment::start("a").await;
    let route = a.route(None);
    let tenants =
        Tenants::idling(Arc::new(StaticRoutes::new(RouteTable::any(route.clone()))), Duration::from_millis(300));
    let sweeping = tokio::spawn({
        let tenants = tenants.clone();
        async move { tenants.sweep().await }
    });
    {
        let entered = tenants.enter(&route).unwrap();
        assert!(entered.tenant.status(&tenants, "a", false, far()).await.unwrap().is_some());
        a.until(|seen| seen.actives.iter().any(|active| active.connections == 1)).await;
    }
    a.until(|seen| seen.actives.iter().any(|active| active.leaving)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let last = a.seen(|seen| seen.actives.last().copied()).unwrap();
    assert!(last.leaving && last.connections == 0, "{last:?}");
    sweeping.abort();
}

fn far() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(10)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tenant_whose_route_names_another_core_closes_and_links_anew() {
    let (a, b) = (Environment::start("a").await, Environment::start("b").await);
    let route = a.route(None);
    let routes = Arc::new(StaticRoutes::new(RouteTable::any(route.clone())));
    let tenants = Tenants::idling(routes.clone(), Duration::from_secs(60));
    let maintaining = tokio::spawn({
        let tenants = tenants.clone();
        async move { tenants.maintain().await }
    });
    let first = tenants.enter(&route).unwrap();
    assert!(first.tenant.status(&tenants, "a", false, far()).await.unwrap().is_some());

    // The environment's core moved to `b`'s, with the credential it takes.
    let moved = crate::Route { environment: "a".into(), ..b.route(None) };
    routes.replace(RouteTable::any(moved.clone()));
    tokio::time::timeout(Duration::from_secs(10), first.tenant.closed()).await.expect("the old tenant closed");
    let old = first.tenant.clone();
    drop(first);
    a.until(|seen| seen.actives.iter().any(|active| active.leaving)).await;
    let second = tenants.enter(&moved).unwrap();
    assert!(!Arc::ptr_eq(&old, &second.tenant));
    assert!(second.tenant.status(&tenants, "a", false, far()).await.unwrap().is_some());
    b.until(|seen| !seen.actives.is_empty()).await;
    maintaining.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_broken_link_closes_its_own_environments_players_only() {
    let (a, b) = (Environment::start("a").await, Environment::start("b").await);
    let gateway = Gateway::start(two(&a, &b, None)).await;
    let (mut alex, _alex_jvm) = Client::join(gateway.address, "a.example", "Alex", &a).await;
    let (mut sam, mut sam_jvm) = Client::join(gateway.address, "b.example", "Sam", &b).await;

    a.break_link();
    closed(&mut alex.transport).await;
    assert_eq!(gateway.refusal("a.example", "Alex").await, "Server temporarily unavailable");

    // The other environment's player still plays.
    sam_jvm.write_packet(&PlayKeepAlive { keep_alive_id: 7 }).await.unwrap();
    assert_eq!(sam.read::<PlayKeepAlive>().await.keep_alive_id, 7);
    gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_environment_at_its_connection_limit_refuses_logins_while_others_take_them() {
    let (a, b) = (Environment::start("a").await, Environment::start("b").await);
    let one = Limits { connections: NonZeroUsize::MIN, ..Limits::default() };
    let gateway = Gateway::start(two(&a, &b, Some(one))).await;
    // A ping answered but not finished holds the environment's one connection.
    let mut held = gateway.status("a.example").await;
    decode_packet::<StatusResponse>(&held.read_frame(65536).await.unwrap()).unwrap();

    assert_eq!(gateway.refusal("a.example", "Alex").await, "This server is full.");
    let (_sam, _sam_jvm) = Client::join(gateway.address, "b.example", "Sam", &b).await;
    drop(held);
    gateway.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_drain_hands_each_player_off_to_the_hostname_they_joined() {
    let a = Environment::start("a").await;
    let gateway = Gateway::start(RouteTable::new([("a.example".into(), a.route(None))])).await;
    let (mut alex, _alex_jvm) = Client::join(gateway.address, "a.example", "Alex", &a).await;

    gateway.drain.start();
    let transfer = alex.read::<PlayTransfer>().await;
    assert_eq!((transfer.host.as_str(), transfer.port.0), ("a.example", i32::from(gateway.address.port())));
    assert_eq!(a.seen(|seen| seen.withdrawals.iter().map(|(_, handoff)| *handoff).collect::<Vec<_>>()), [true]);

    // With every player handed off, the gateway stops, and core hears it leave.
    tokio::time::timeout(Duration::from_secs(10), gateway.running).await.unwrap().unwrap().unwrap();
    let last = a.seen(|seen| seen.actives.last().copied()).unwrap();
    assert!(last.leaving, "{last:?}");
}
