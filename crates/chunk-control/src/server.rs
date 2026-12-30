//! Embeddable control server with explicit host ownership.
use crate::{Control, ControlConnection, Host, Operations};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{TcpListener, TcpSocket, TcpStream},
    sync::oneshot,
};
use tokio_stream::{Stream, StreamExt, wrappers::TcpListenerStream};
use tokio_util::sync::CancellationToken;

/// Builds the services control serves on its listener, from control, its credential, a token cancelled when the
/// transport begins shutting down, after hosts have stopped, which must end their open streams, and control's accepted
/// operations, which it awaits before it stops hosts.
pub type Services =
    Box<dyn FnOnce(&Arc<Control>, &str, CancellationToken, Operations) -> tonic::service::Routes + Send>;

pub struct Config {
    /// Holds the credential and the host's local files; durable state lives in the environment's store.
    pub state: PathBuf,
    pub system: chunk_backend::System,
    pub connection: PathBuf,
    /// Loopback listener control serves on.
    pub listener: TcpListener,
    /// Listener other machines reach core on, serving the same services. It drops connections from peers that aren't
    /// loopback or private, so it may bind an unspecified address.
    pub network: Option<TcpListener>,
    pub control: crate::Config,
    pub host: Arc<dyn Host>,
    /// Drops every control row before serving, as when a local session starts over.
    pub fresh: bool,
    pub services: Option<Services>,
}

/// A serving control, which activates and retires releases.
pub struct Ready {
    pub connection: ControlConnection,
    pub control: Arc<Control>,
    /// The network listener's address.
    pub network: Option<SocketAddr>,
}

/// Serves control requests and awaits accepted operations before stopping hosts. Stops once the environment store
/// can no longer commit, such as after another store took over the environment.
/// # Errors
/// Reports configuration, durable-state, transport and shutdown errors, and a stopped environment store.
pub async fn run(config: Config, ready: oneshot::Sender<Ready>, stop: CancellationToken) -> io::Result<()> {
    let listener = config.listener;
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() {
        return Err(io::Error::other("control must bind loopback"));
    }
    config.host.configure(format!("http://{address}")).map_err(io::Error::other)?;
    let network = config.network;
    let network_address = network.as_ref().map(TcpListener::local_addr).transpose()?;
    let path = config.connection;
    let services = config.services;
    let (control, token) = tokio::task::spawn_blocking(move || -> io::Result<_> {
        std::fs::create_dir_all(&config.state)?;
        let token = credential(&config.state.join("token"))?;
        let control =
            Control::open(config.system, config.control, config.host, config.fresh).map_err(io::Error::other)?;
        Ok((control, token))
    })
    .await
    .map_err(io::Error::other)??;
    let operations = Operations::default();
    let executor = CancellationToken::new();
    let capacity = tokio::spawn({
        let (control, executor) = (control.clone(), executor.clone());
        async move { control.run_capacity(&executor).await }
    });
    // Ends the transport and the services' open streams once hosts have stopped, so a JVM following its topic is still
    // sent `stop`.
    let transport = CancellationToken::new();
    // Cancelled once control stops reconciling, so hosts can stop.
    let closing = CancellationToken::new();
    let serve = Box::pin(async {
        let connection = ControlConnection { endpoint: format!("http://{address}"), token };
        if path.exists() {
            let old: ControlConnection = chunk_service::read(&path)?;
            if old.token != connection.token {
                return Err(io::Error::other("connection file belongs to another control authority"));
            }
        }
        let _record = chunk_service::Record::publish(&path, &connection)?;
        let routes = services.map_or_else(tonic::service::Routes::default, |services| {
            services(&control, &connection.token, transport.clone(), operations.clone())
        });
        let _ = ready.send(Ready { connection, control: control.clone(), network: network_address });
        let connections = chunk_service::Connections::default();
        let network: Pin<Box<dyn Stream<Item = io::Result<TcpStream>> + Send>> = match network {
            Some(network) => Box::pin(accept(network, chunk_service::net::private)),
            None => Box::pin(tokio_stream::pending()),
        };
        let incoming = TcpListenerStream::new(listener).merge(network).map(|stream| {
            let stream = stream?;
            stream.set_nodelay(true)?;
            Ok::<_, io::Error>(connections.track(stream))
        });
        let server = grpc_server()
            .add_routes(routes)
            .serve_with_incoming_shutdown(incoming, transport.clone().cancelled_owned());
        tokio::pin!(server);
        let reconcile = reconcile(&control, &stop);
        tokio::pin!(reconcile);
        let health = monitor_health(&control, &stop);
        tokio::pin!(health);
        tracing::info!(%address, network = ?network_address, "control ready");
        let result = tokio::select! {
            result = &mut server => {
                stop.cancel();
                return result.map_err(io::Error::other).and(reconcile.await);
            }
            () = &mut health => reconcile.await,
            reconciled = &mut reconcile => reconciled,
        };
        stop.cancel();
        closing.cancel();
        tokio::select! {
            exited = &mut server => return result.and(exited.map_err(io::Error::other)),
            () = transport.cancelled() => {}
        }
        let grace = if control.handing_over() { HAND_OVER_WAIT } else { chunk_service::GRACE };
        result.and(connections.drain("control", server, grace).await.map_err(io::Error::other))
    });
    let serving = async {
        let result = serve.await;
        closing.cancel();
        result
    };
    let stopping = stop_hosts(&control, &operations, capacity, &executor, &closing, &transport);
    let (result, stopped) = tokio::join!(serving, stopping);
    result.and(stopped).and(control.close().map_err(io::Error::other))
}

/// How long a control that hands its hosts over waits for accepted operations, such as claims waiting for capacity, and
/// then for its connections to drain: every player waits meanwhile, and callers repeat what is cut off.
const HAND_OVER_WAIT: Duration = Duration::from_millis(250);

/// Once `closing` is cancelled, stops admitting operations, awaits accepted ones, stops the capacity executor and
/// then every host, unless control is handing them over, and only then cancels `transport`.
async fn stop_hosts(
    control: &Control,
    operations: &Operations,
    capacity: tokio::task::JoinHandle<()>,
    executor: &CancellationToken,
    closing: &CancellationToken,
    transport: &CancellationToken,
) -> io::Result<()> {
    closing.cancelled().await;
    // Otherwise new operations could keep the tracker from ever emptying.
    control.stop_admitting();
    operations.close();
    if control.handing_over() {
        let _ = tokio::time::timeout(HAND_OVER_WAIT, operations.wait()).await;
    } else {
        operations.wait().await;
    }
    // Accepted operations may wait on capacity, so the executor stops after them and before hosts stop.
    executor.cancel();
    let executed = capacity.await.map_err(io::Error::other);
    let stopped = control.shutdown().await.map_err(io::Error::other);
    transport.cancel();
    executed.and(stopped)
}

/// The gRPC server core's listeners serve. A gateway carries every login's calls and its own topic on one connection,
/// so when a stall lets many calls time out, their clients reset more streams than h2's default allowance of 20 before
/// the server accepts them, and h2 would close the connection with the topic. The allowance stays bounded, since each
/// such stream holds memory until accepted.
fn grpc_server() -> tonic::transport::Server {
    tonic::transport::Server::builder().http2_max_pending_accept_reset_streams(Some(PENDING_RESETS))
}

/// Streams a connection's client may reset before the server accepts them.
const PENDING_RESETS: usize = 1024;

/// Reconciles control every 2 seconds until `stop` is cancelled, or fails once the environment store has stopped.
async fn reconcile(control: &Arc<Control>, stop: &CancellationToken) -> io::Result<()> {
    let mut timer = tokio::time::interval(Duration::from_secs(2));
    loop {
        tokio::select! { () = stop.cancelled() => return Ok(()), _ = timer.tick() => {} }
        if control.store_stopped() {
            tracing::error!("environment store stopped; stopping control");
            return Err(io::Error::other("environment store stopped"));
        }
        if let Err(error) = control.reconcile_all().await {
            tracing::warn!(%error, "control reconciliation unavailable");
        }
    }
}

pub(super) async fn monitor_health(control: &Arc<Control>, stop: &CancellationToken) {
    let mut timer = tokio::time::interval(Duration::from_secs(5));
    // Missed samples must not turn one JVM tick into several failed health checks.
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! { () = stop.cancelled() => break, _ = timer.tick() => {} }
        if let Err(error) = control.poll_health() {
            tracing::warn!(%error, "node health poll failed");
        }
    }
}

/// Binds the network listener at `address`. An IPv6 address is dual-stack whatever the host's default, so IPv4 peers
/// arrive as IPv4-mapped addresses.
/// # Errors
/// Reports a failed bind.
pub async fn network_listener(address: SocketAddr) -> io::Result<TcpListener> {
    if address.is_ipv4() {
        return TcpListener::bind(address).await;
    }
    let socket = TcpSocket::new_v6()?;
    socket2::SockRef::from(&socket).set_only_v6(false)?;
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.bind(address)?;
    socket.listen(1024)
}

/// The connections `listener` accepts, dropping those from peers `admit` refuses.
fn accept(listener: TcpListener, admit: fn(IpAddr) -> bool) -> impl Stream<Item = io::Result<TcpStream>> {
    TcpListenerStream::new(listener).filter(move |stream| {
        let Ok(stream) = stream else { return true };
        let peer = stream.peer_addr();
        let admitted = peer.as_ref().is_ok_and(|peer| admit(peer.ip()));
        if !admitted {
            tracing::debug!(?peer, "dropped a connection from a peer that isn't private");
        }
        admitted
    })
}

/// Loads control's credential, refusing a persisted one too short to be a secret.
pub(crate) fn credential(path: &Path) -> io::Result<String> {
    let token = chunk_service::secret(path)?;
    if token.len() < 32 {
        return Err(io::Error::other("control credential too short"));
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{convert::Infallible, future::Pending, task::Poll};
    use tokio::io::AsyncReadExt;
    use tonic::{body::Body, codegen::http, server::NamedService};

    /// A service that never answers, as one stalled behind a slow commit.
    #[derive(Clone)]
    struct Stalled;

    impl NamedService for Stalled {
        const NAME: &'static str = "test.Stalled";
    }

    impl tonic::codegen::Service<http::Request<Body>> for Stalled {
        type Response = http::Response<Body>;
        type Error = Infallible;
        type Future = Pending<Result<Self::Response, Infallible>>;

        fn poll_ready(&mut self, _: &mut std::task::Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, _: http::Request<Body>) -> Self::Future {
            std::future::pending()
        }
    }

    #[tokio::test]
    async fn a_stalled_server_keeps_the_connection_whose_calls_timed_out_meanwhile() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let server = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let handle = server.handle().clone();
        std::thread::spawn(move || {
            server.block_on(async {
                let listener = TcpListenerStream::new(TcpListener::from_std(listener).unwrap());
                grpc_server().add_service(Stalled).serve_with_incoming(listener).await
            })
        });
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}")).unwrap();
        let channel = channel.connect().await.unwrap();
        let call = |timeout: Option<Duration>| {
            let mut client = tonic::client::Grpc::new(channel.clone());
            async move {
                client.ready().await.unwrap();
                let mut request = tonic::Request::new(());
                if let Some(timeout) = timeout {
                    request.set_timeout(timeout);
                }
                let path = http::uri::PathAndQuery::from_static("/test.Stalled/Call");
                client.unary::<(), (), _>(request, path, tonic_prost::ProstCodec::default()).await
            }
        };
        // A long call shares the connection, as the gateway's topic does.
        let long = tokio::spawn(call(None));
        tokio::time::sleep(Duration::from_millis(100)).await;
        // The server's runtime stalls while more calls than h2's default allowance time out and reset their streams.
        let (stalled, stalling) = std::sync::mpsc::channel();
        handle.spawn(async move {
            stalled.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(500));
        });
        stalling.recv().unwrap();
        let calls: Vec<_> = (0..40).map(|_| tokio::spawn(call(Some(Duration::from_millis(50))))).collect();
        for call in calls {
            assert!(call.await.unwrap().is_err());
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert!(!long.is_finished(), "{:?}", long.await);
    }

    #[tokio::test]
    async fn the_network_listener_drops_peers_it_refuses() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut refused = std::pin::pin!(accept(listener, |_| false));
        let mut client = TcpStream::connect(address).await.unwrap();
        let mut byte = [0];
        tokio::select! {
            accepted = refused.next() => panic!("accepted {accepted:?}"),
            read = client.read(&mut byte) => assert!(read.is_err() || read.is_ok_and(|read| read == 0)),
        }

        // An unspecified IPv6 bind is dual-stack and sees IPv4 peers as IPv4-mapped addresses.
        let listener = network_listener("[::]:0".parse().unwrap()).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut admitted = std::pin::pin!(accept(listener, chunk_service::net::private));
        let _client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let peer = admitted.next().await.unwrap().unwrap().peer_addr().unwrap().ip();
        assert_eq!(peer, "::ffff:127.0.0.1".parse::<IpAddr>().unwrap());
    }
}
