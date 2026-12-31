mod admission;
mod authentication;
mod claim;
mod configuration;
mod connection;
mod drain;
mod gameplay;
mod http;
mod limits;
mod managed;
mod platform;
mod proxy_header;
mod routed;
mod sleeping;
mod tenants;
mod transport;

#[cfg(feature = "bench-support")]
pub use managed::benchmark;
#[cfg(feature = "test-support")]
pub use managed::testing;

pub use drain::Drain;

use admission::{Admission, Permit};
use authentication::Authentication;
use limits::Metered;
use tenants::Tenants;

use std::{
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, PoisonError, RwLock},
    time::Duration,
};

use chunk_protocol::{
    McString, encode_packet,
    versions::SUPPORTED,
    versions::v26_4::{LoginDisconnect, StatusResponse},
};
#[cfg(unix)]
use tokio::net::TcpSocket;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, sleep, sleep_until, timeout},
};

use crate::{Config, Reports};

/// The login refusal that names the supported versions.
fn unsupported_version() -> io::Result<Vec<u8>> {
    let supported_names = SUPPORTED.iter().map(|version| version.name).collect::<Vec<_>>().join(", ");
    encode_packet(&LoginDisconnect {
        reason: McString::new(
            serde_json::json!({
                "text": format!("Unsupported Minecraft version. This server supports {supported_names}.")
            })
            .to_string(),
        )
        .map_err(invalid_config)?,
    })
    .map_err(invalid_config)
}

/// A status response advertising the newest supported version.
fn status_packet(motd: &str, online: u32, max: u32) -> io::Result<Vec<u8>> {
    encode_status(status_json(motd, online, max, None)?)
}

/// A status advertising the newest supported version, as JSON.
fn status_json(motd: &str, online: u32, max: u32, favicon: Option<&str>) -> io::Result<String> {
    let version = SUPPORTED.last().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "no Minecraft version enabled; enable a version feature")
    })?;
    let mut json = serde_json::json!({
        "version": { "name": version.name, "protocol": version.protocol },
        "players": { "max": max, "online": online },
        "description": { "text": motd },
        // Gameplay servers neither check nor re-sign chat signatures, so clients shouldn't expect them to.
        "enforcesSecureChat": false,
    });
    if let Some(favicon) = favicon {
        json["favicon"] = favicon.into();
    }
    Ok(json.to_string())
}

fn encode_status(json: String) -> io::Result<Vec<u8>> {
    encode_packet(&StatusResponse { json: McString::new(json).map_err(invalid_config)? }).map_err(invalid_config)
}

fn invalid_config(error: chunk_protocol::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, error)
}

/// Unauthenticated connections one client may hold.
const UNAUTHENTICATED_PER_CLIENT: usize = 32;

/// What every connection shares.
struct Shared {
    config: Config,
    admission: Admission,
    unsupported_version: Vec<u8>,
    authentication: Authentication,
    tenants: Arc<Tenants>,
    drain: Drain,
    reports: Arc<Reports>,
}

pub struct Proxy {
    listener: TcpListener,
    http: Option<TcpListener>,
    shared: Arc<Shared>,
}

/// A tenant's platform at its current deployment, which follows core's `deployment` topic. Established connections
/// keep the platform they routed with.
#[derive(Clone)]
pub(super) struct Retarget(Arc<RwLock<platform::Platform>>);

impl Retarget {
    fn new(platform: platform::Platform) -> Self {
        Self(Arc::new(RwLock::new(platform)))
    }

    /// Routes later connections through `target`'s deployment, keeping the current core client and gateway identity.
    #[cfg(test)]
    fn replace(&self, target: platform::PlatformTarget) {
        let mut platform = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *platform = platform.retarget(target);
    }

    /// Routes later connections through `deployment`.
    fn deploy(&self, deployment: &str) {
        let mut platform = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *platform = platform.bind(deployment);
    }

    /// The platform later connections use.
    fn platform(&self) -> platform::Platform {
        self.0.read().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Proxy {
    /// Validates `config` before binding the listener.
    ///
    /// # Errors
    /// Returns configuration validation or socket binding errors.
    pub async fn bind(address: SocketAddr, config: Config) -> io::Result<Self> {
        if config.connection_timeout.is_zero() || config.configuration_timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "connection and configuration timeouts must be positive",
            ));
        }
        if config.compression_threshold.is_some_and(|threshold| threshold > chunk_protocol::MAX_FRAME_SIZE) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "compression threshold exceeds frame limit"));
        }
        let unsupported_version = unsupported_version()?;
        if config.offline_logins {
            tracing::warn!(
                "OFFLINE LOGINS ENABLED: players are not authenticated and can join under any name; for local testing only"
            );
        }
        let authentication = Authentication::new(config.offline_logins)?;
        let reports = Arc::<Reports>::default();
        let tenants = Tenants::new(config.routes.clone(), config.limits, reports.clone());
        let listener = listen(address, config.share_port).await?;
        tracing::info!(address = %listener.local_addr()?, "Minecraft listener ready");
        let http = match config.http_bind {
            Some(address) => Some(listen(address, config.share_port).await?),
            None => None,
        };
        let drain = Drain::default();
        let admission = Admission::new(UNAUTHENTICATED_PER_CLIENT);
        let shared = Shared { config, admission, unsupported_version, authentication, tenants, drain, reports };
        Ok(Self { listener, http, shared: Arc::new(shared) })
    }

    /// # Errors
    /// Returns the underlying socket error if its address cannot be read.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    /// The HTTP listener's address, if configured.
    /// # Errors
    /// Returns the underlying socket error if its address cannot be read.
    pub fn http_addr(&self) -> io::Result<Option<SocketAddr>> {
        self.http.as_ref().map(TcpListener::local_addr).transpose()
    }

    /// A handle that starts this gateway's drain and tells whether it accepts connections.
    #[must_use]
    pub fn drain(&self) -> Drain {
        self.shared.drain.clone()
    }

    /// The tenants of the environments this gateway serves.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn tenants(&self) -> testing::Tenants {
        testing::Tenants(self.shared.tenants.clone())
    }

    /// The statuses this gateway answered, for management to keep.
    #[must_use]
    pub fn reports(&self) -> Arc<Reports> {
        self.shared.reports.clone()
    }

    /// Serves until `shutdown`, or until a drain, which closes the listener, ends with its last connection or at its
    /// deadline. It then closes every player socket, joins their tasks, and closes each environment's tenant, telling its
    /// core this gateway is leaving.
    ///
    /// # Errors
    /// Returns shutdown-signal errors. Accept errors are retried with backoff. Client failures are logged and do not
    /// stop the listener.
    pub async fn run(self, shutdown: impl Future<Output = io::Result<()>>) -> io::Result<()> {
        let Self { listener, http, shared } = self;
        tokio::pin!(shutdown);
        let maintain = shared.tenants.maintain();
        let draining = shared.drain.run(shared.config.drain_cutoff);
        let drain_deadline = async {
            shared.drain.everyone().await;
            sleep(drain::DEADLINE).await;
        };
        tokio::pin!(maintain, draining, drain_deadline);
        let mut listener = Some(listener);
        let mut connections = JoinSet::new();
        if let Some(http) = http {
            connections.spawn(http::serve(http, shared.clone()));
        }
        let mut accept_after = Instant::now();
        let result = loop {
            if listener.is_none() && connections.is_empty() {
                tracing::info!("drained every connection");
                break Ok(());
            }
            tokio::select! {
                biased;
                result = &mut shutdown => break result,
                () = &mut drain_deadline => {
                    tracing::warn!(connections = connections.len(), "drain deadline reached; closing what remains");
                    break Ok(());
                }
                never = &mut maintain => match never {},
                never = &mut draining => match never {},
                () = shared.drain.started(), if listener.is_some() => {
                    tracing::info!("draining");
                    for (stream, peer) in listener.take().map(queued).unwrap_or_default() {
                        connect(&mut connections, &shared, stream, peer);
                    }
                }
                Some(result) = connections.join_next(), if !connections.is_empty() => {
                    if let Err(error) = result {
                        tracing::error!(%error, "connection task failed");
                    }
                }
                accepted = async {
                    sleep_until(accept_after).await;
                    match &listener {
                        Some(listener) => listener.accept().await,
                        None => std::future::pending().await,
                    }
                } => match accepted {
                    Ok((stream, peer)) => connect(&mut connections, &shared, stream, peer),
                    Err(error) => {
                        tracing::warn!(%error, "accept failed; retrying");
                        accept_after = Instant::now() + Duration::from_millis(100);
                    }
                }
            }
        };
        drop(listener);
        connections.shutdown().await;
        shared.tenants.close().await;
        result
    }
}

/// Listens on `address`, which `shared` lets other gateways of the same user listen on too.
async fn listen(address: SocketAddr, shared: bool) -> io::Result<TcpListener> {
    #[cfg(unix)]
    if shared {
        let socket = if address.is_ipv4() { TcpSocket::new_v4() } else { TcpSocket::new_v6() }?;
        socket.set_reuseaddr(true)?;
        socket.set_reuseport(true)?;
        socket.bind(address)?;
        return socket.listen(1024);
    }
    #[cfg(not(unix))]
    let _ = shared;
    TcpListener::bind(address).await
}

/// Closes `listener`, returning the connections it had already taken from clients, which closing would reset.
fn queued(listener: TcpListener) -> Vec<(TcpStream, SocketAddr)> {
    let Ok(listener) = listener.into_std() else { return Vec::new() };
    let accept = || {
        let (stream, peer) = listener.accept().ok()?;
        stream.set_nonblocking(true).ok()?;
        Some((TcpStream::from_std(stream).ok()?, peer))
    };
    std::iter::from_fn(accept).collect()
}

/// Serves `stream` as one of `connections`, or closes it when they are at their limit.
fn connect(connections: &mut JoinSet<()>, shared: &Arc<Shared>, stream: TcpStream, peer: SocketAddr) {
    if connections.len() >= shared.config.max_connections.get() {
        return;
    }
    // Relay writes are already batched; small packets should not wait for ACKs.
    if let Err(error) = stream.set_nodelay(true) {
        tracing::debug!(%peer, %error, "could not disable Nagle's algorithm");
    }
    connections.spawn(serve(stream, peer, shared.clone()));
}

/// Serves one player connection, through its route, once its client holds few enough
/// unauthenticated connections.
async fn serve(mut stream: TcpStream, peer: SocketAddr, shared: Arc<Shared>) {
    let deadline = shared.config.connection_timeout;
    let Some(peer) = player_address(&mut stream, peer, &shared.config.trusted_proxies, deadline).await else { return };
    let Some(permit) = shared.admission.admit(peer.ip()) else { return };
    if let Err(error) = Box::pin(routed::serve(Metered::new(stream), &shared, permit)).await {
        tracing::debug!(%peer, %error, "connection closed");
    }
}

/// The player's address: the peer's, or the one a trusted load balancer's PROXY header names. None once such a
/// connection fails or sends no header within `deadline`.
async fn player_address(
    stream: &mut TcpStream,
    peer: SocketAddr,
    trusted: &crate::TrustedProxies,
    deadline: Duration,
) -> Option<SocketAddr> {
    match timeout(deadline, proxy_header::player_address(stream, peer, trusted)).await {
        Ok(Ok(player)) => Some(player),
        Ok(Err(error)) => {
            tracing::debug!(%peer, %error, "load balancer connection closed");
            None
        }
        Err(_) => {
            tracing::debug!(%peer, "load balancer connection sent no PROXY header in time");
            None
        }
    }
}
