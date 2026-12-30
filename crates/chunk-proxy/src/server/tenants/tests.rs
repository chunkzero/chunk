mod fake;

use std::{io, net::SocketAddr, num::NonZeroUsize, sync::Arc, time::Duration};

use chunk_proto::sync::v1::WithdrawArguments;
use chunk_protocol::{
    McString, Packet, VarInt,
    commands::SystemMessage,
    decode_packet,
    versions::v26_4::{Handshake, LoginDisconnect, PlayKeepAlive, PlayTransfer, StatusRequest, StatusResponse},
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
        Self::start_with(routes, Duration::from_secs(3600)).await
    }

    async fn start_with(routes: RouteTable, drain_cutoff: Duration) -> Self {
        Self::bind("127.0.0.1:0".parse().unwrap(), routes, drain_cutoff).await
    }

    async fn bind(address: SocketAddr, routes: RouteTable, drain_cutoff: Duration) -> Self {
        let config = Config {
            share_port: true,
            drain_cutoff,
            routes: Arc::new(StaticRoutes::new(routes)),
            offline_logins: true,
            compression_threshold: None,
            ..Config::default()
        };
        let proxy = Proxy::bind(address, config).await.unwrap();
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
            protocol_version: VarInt(779),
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
        self.stopped().await;
    }

    /// Waits until the gateway stops on its own.
    async fn stopped(self) {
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
async fn a_player_who_moves_on_a_draining_gateway_lands_in_the_destination_through_another() {
    let a = Environment::start("a").await;
    let old = Gateway::start(RouteTable::new([("a.example".into(), a.route(None))])).await;
    let route = a.route_through("replacement", None);
    let new = Gateway::start(RouteTable::new([("a.example".into(), route)])).await;
    let (mut alex, mut jvm) = Client::join(old.address, "a.example", "Alex", &a).await;

    // The player keeps playing on the draining gateway, which takes no more connections.
    old.drain.start();
    refused(old.address).await;
    jvm.write_packet(&PlayKeepAlive { keep_alive_id: 7 }).await.unwrap();
    assert_eq!(alex.read::<PlayKeepAlive>().await.keep_alive_id, 7);
    assert!(a.seen(|seen| seen.withdrawals.is_empty()));

    a.queue_move("move");
    let transfer = alex.read::<PlayTransfer>().await;
    assert_eq!((transfer.host.as_str(), transfer.port.0), ("a.example", i32::from(old.address.port())));
    let handoff = WithdrawArguments { handoff: true, destination: "move".into() };
    assert_eq!(a.seen(|seen| seen.withdrawals.clone()), [handoff]);
    // With its last player gone, the old gateway stops, and core hears it leave.
    old.stopped().await;
    assert!(a.seen(|seen| seen.actives.iter().any(|active| active.leaving)));

    let (_alex, _jvm) = Client::join(new.address, "a.example", "Alex", &a).await;
    assert_eq!(a.seen(|seen| seen.reconnects.clone()), ["", "destination"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_player_who_stays_is_warned_and_handed_off_at_the_cutoff() {
    let a = Environment::start("a").await;
    let routes = RouteTable::new([("a.example".into(), a.route(None))]);
    // The last notice comes 30 seconds before the cutoff.
    let gateway = Gateway::start_with(routes, Duration::from_secs(32)).await;
    let (mut alex, _jvm) = Client::join(gateway.address, "a.example", "Alex", &a).await;

    gateway.drain.start();
    let started = tokio::time::Instant::now();
    alex.read_frame_of(SystemMessage::ID, Duration::from_secs(10)).await;
    assert!(a.seen(|seen| seen.withdrawals.is_empty()));
    alex.read_frame_of(PlayTransfer::ID, Duration::from_secs(40)).await;
    assert!(started.elapsed() >= Duration::from_secs(32));
    let handoff = WithdrawArguments { handoff: true, destination: String::new() };
    assert_eq!(a.seen(|seen| seen.withdrawals.clone()), [handoff]);
    gateway.stopped().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_draining_gateway_told_to_hands_everyone_off_at_once() {
    let a = Environment::start("a").await;
    let gateway = Gateway::start(RouteTable::new([("a.example".into(), a.route(None))])).await;
    let (mut alex, _alex_jvm) = Client::join(gateway.address, "a.example", "Alex", &a).await;

    gateway.drain.start();
    refused(gateway.address).await;
    gateway.drain.hand_off_now();
    let transfer = alex.read::<PlayTransfer>().await;
    assert_eq!((transfer.host.as_str(), transfer.port.0), ("a.example", i32::from(gateway.address.port())));
    let handoff = WithdrawArguments { handoff: true, destination: String::new() };
    assert_eq!(a.seen(|seen| seen.withdrawals.clone()), [handoff]);
    gateway.stopped().await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gateways_sharing_a_port_leave_it_to_the_one_not_draining() {
    let (old_core, new_core) = (Environment::start("old").await, Environment::start("new").await);
    let old = Gateway::start(RouteTable::any(old_core.route(None))).await;
    let new = Gateway::bind(old.address, RouteTable::any(new_core.route(None)), Duration::from_secs(3600)).await;
    assert_eq!(new.address, old.address);
    // Connections already waiting when the drain starts are still served, by either.
    let mut waiting = Vec::new();
    for _ in 0..16 {
        waiting.push(new.status("play.example").await);
    }
    old.drain.start();
    for mut status in waiting {
        decode_packet::<StatusResponse>(&status.read_frame(65536).await.unwrap()).unwrap();
    }
    old.stopped().await;
    for _ in 0..16 {
        assert_eq!(new.motd("play.example").await, "new");
    }
    new.stop().await;
}

/// Waits until nothing listens at `address`.
async fn refused(address: SocketAddr) {
    let closed = async { while TcpStream::connect(address).await.is_ok() {} };
    tokio::time::timeout(Duration::from_secs(5), closed).await.unwrap();
}
