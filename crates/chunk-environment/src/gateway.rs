mod remote;

pub use remote::RemoteCore;
pub(crate) use remote::run as run_remote;

use crate::Running;
use std::{io, net::SocketAddr, num::NonZeroUsize, sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

pub use chunk_proxy::{Limits, Reports, Route, TrustedEdges};

/// The longest login deadline, in seconds; a larger one could overflow the deadline's `Instant`.
pub const MAX_CONNECTION_TIMEOUT_SECONDS: u64 = 3600;

#[derive(Clone)]
pub struct GatewayConfig {
    pub bind: SocketAddr,
    pub motd: String,
    pub max_connections: NonZeroUsize,
    /// What the environment may use of the gateway.
    pub limits: Limits,
    /// Deadline for a player's whole login exchange, authentication included.
    pub connection_timeout: Duration,
    /// Accepts unauthenticated logins, for local testing and smoke tests only.
    pub offline_logins: bool,
    /// Edges whose connections name the player with a PROXY protocol v2 header.
    pub trusted_edges: TrustedEdges,
}

impl GatewayConfig {
    /// Listens on `bind` with the proxy's default status message, limits and login deadline.
    #[must_use]
    pub fn new(bind: SocketAddr) -> Self {
        let defaults = chunk_proxy::Config::default();
        Self {
            bind,
            motd: defaults.motd,
            max_connections: defaults.max_connections,
            limits: defaults.limits,
            connection_timeout: defaults.connection_timeout,
            offline_logins: false,
            trusted_edges: defaults.trusted_edges,
        }
    }
}

/// The player listener, which admits and routes players through core.
pub struct Gateway {
    running: Running,
    drain: chunk_proxy::Drain,
    address: SocketAddr,
    reports: Arc<Reports>,
}

impl Gateway {
    /// Starts the listener, which sends every player to `route`'s environment.
    /// # Errors
    /// Reports proxy configuration and bind errors.
    pub async fn start(config: GatewayConfig, route: Route) -> io::Result<Self> {
        let routes = chunk_proxy::StaticRoutes::new(chunk_proxy::RouteTable::any(route));
        let proxy = chunk_proxy::Proxy::bind(
            config.bind,
            chunk_proxy::Config {
                routes: Some(Arc::new(routes)),
                motd: config.motd,
                max_connections: config.max_connections,
                limits: config.limits,
                connection_timeout: config.connection_timeout,
                offline_logins: config.offline_logins,
                trusted_edges: config.trusted_edges,
                ..Default::default()
            },
        )
        .await?;
        let address = proxy.local_addr()?;
        let (drain, reports) = (proxy.drain(), proxy.reports());
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(proxy.run(async move {
            shutdown.cancelled().await;
            Ok(())
        }));
        Ok(Self { running: Running { stop, task }, drain, address, reports })
    }

    /// Where the listener accepts players.
    #[must_use]
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// The statuses the listener answered and the clients that failed authentication at it.
    #[must_use]
    pub fn reports(&self) -> &Reports {
        &self.reports
    }

    /// Whether the listener stopped.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.running.task.is_finished()
    }

    /// Starts closing the listener and every player connection, which [`Self::stop`] waits for.
    pub(crate) fn close(&self) {
        self.running.stop.cancel();
    }

    /// Hands every player off to another gateway, refusing new logins meanwhile, then stops once none remain or the
    /// drain's deadline passes.
    /// # Errors
    /// Reports listener and shutdown errors.
    pub async fn drain(self) -> io::Result<()> {
        self.drain.start();
        self.running.task.await.map_err(io::Error::other)?
    }

    /// Closes the listener and every player connection.
    /// # Errors
    /// Reports listener and shutdown errors.
    pub async fn stop(self) -> io::Result<()> {
        self.running.stop().await
    }
}
