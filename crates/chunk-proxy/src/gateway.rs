//! The `chunk-gateway` process: one member of an install's gateway fleet, which serves players of every environment
//! management routes to it, waking sleeping ones, and reports the statuses it answered back to management.

mod health;
mod routes;

pub use health::check;
pub use routes::ManagementRoutes;

use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    num::{NonZeroU32, NonZeroU64},
    sync::Arc,
    time::Duration,
};

use chunk_management::{Client, v1};
use chunk_service::{optional, required};
use tokio::{net::TcpListener, time::MissedTickBehavior};

use crate::{Drain, Limits, MAX_CONNECTION_TIMEOUT_SECONDS, Proxy, Reports, TrustedProxies};

/// How often the statuses answered are reported.
const REPORT_EVERY: Duration = Duration::from_secs(10);
const REPORT_TIMEOUT: Duration = Duration::from_secs(10);
/// Statuses per report, within what management accepts.
const REPORT_BATCH: usize = 64;

pub struct Config {
    /// Where players connect.
    pub bind: SocketAddr,
    /// Where to serve `GET /ready`; no health listener when unset.
    pub health_bind: Option<SocketAddr>,
    /// The management service routes come from.
    pub management_url: String,
    /// The token management's `GatewayService` accepts.
    pub token: String,
    /// This gateway's stable ID in every environment's core.
    pub id: String,
    pub proxy: crate::Config,
}

impl Config {
    /// Reads `CHUNK_BIND` (default `0.0.0.0:25565`), `CHUNK_HTTP_BIND`, `CHUNK_HEALTH_BIND`, `CHUNK_MANAGEMENT_URL`,
    /// `CHUNK_GATEWAY_TOKEN`, `CHUNK_GATEWAY_ID` (default `HOSTNAME`), `CHUNK_MAX_CONNECTIONS`,
    /// `CHUNK_CONNECTION_TIMEOUT_SECONDS` (1 to 3600), `CHUNK_TRUSTED_PROXIES` (comma-separated IPs or CIDRs of load
    /// balancers that send PROXY protocol v2 headers), `CHUNK_OFFLINE_LOGINS` (`1` admits unauthenticated players under
    /// any name; insecure, for tests only), and each environment's default limits: `CHUNK_ENVIRONMENT_CONNECTIONS`,
    /// `CHUNK_ENVIRONMENT_AUTHENTICATING`, `CHUNK_ENVIRONMENT_LOGIN_RATE` (logins per second), and
    /// `CHUNK_ENVIRONMENT_EGRESS_RATE` and `CHUNK_PLAYER_EGRESS_RATE` (bytes per second), and
    /// `CHUNK_DRAIN_CUTOFF_SECONDS` (default 12 hours).
    /// # Errors
    /// Reports missing or invalid variables.
    pub fn from_env() -> io::Result<Self> {
        let mut proxy = crate::Config::default();
        if let Some(max_connections) = optional("CHUNK_MAX_CONNECTIONS")? {
            proxy.max_connections = max_connections;
        }
        proxy.limits = limits(proxy.limits)?;
        if let Some(timeout) = connection_timeout()? {
            proxy.connection_timeout = timeout;
        }
        if let Some(trusted) = optional::<TrustedProxies>("CHUNK_TRUSTED_PROXIES")? {
            proxy.trusted_proxies = trusted;
        }
        proxy.offline_logins = optional::<String>("CHUNK_OFFLINE_LOGINS")?.as_deref() == Some("1");
        proxy.share_port = true;
        proxy.http_bind = optional("CHUNK_HTTP_BIND")?;
        if let Some(seconds) = optional::<u32>("CHUNK_DRAIN_CUTOFF_SECONDS")? {
            proxy.drain_cutoff = Duration::from_secs(seconds.into());
        }
        let id = match optional::<String>("CHUNK_GATEWAY_ID")? {
            Some(id) => id,
            None => optional("HOSTNAME")?.ok_or_else(|| io::Error::other("CHUNK_GATEWAY_ID is required"))?,
        };
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'/') {
            return Err(io::Error::other("CHUNK_GATEWAY_ID must be 1 to 128 printable ASCII characters without '/'"));
        }
        Ok(Self {
            bind: optional("CHUNK_BIND")?.unwrap_or(([0, 0, 0, 0], 25565).into()),
            health_bind: optional("CHUNK_HEALTH_BIND")?,
            management_url: required("CHUNK_MANAGEMENT_URL")?,
            token: required("CHUNK_GATEWAY_TOKEN")?,
            id,
            proxy,
        })
    }
}

/// Reads each environment's limits over `defaults`.
fn limits(defaults: Limits) -> io::Result<Limits> {
    Ok(Limits {
        connections: optional("CHUNK_ENVIRONMENT_CONNECTIONS")?.unwrap_or(defaults.connections),
        authenticating: optional("CHUNK_ENVIRONMENT_AUTHENTICATING")?.unwrap_or(defaults.authenticating),
        logins_per_second: optional::<NonZeroU32>("CHUNK_ENVIRONMENT_LOGIN_RATE")?
            .map_or(defaults.logins_per_second, NonZeroU32::get),
        egress_bytes_per_second: optional::<NonZeroU64>("CHUNK_ENVIRONMENT_EGRESS_RATE")?
            .map_or(defaults.egress_bytes_per_second, NonZeroU64::get),
        player_egress_bytes_per_second: optional::<NonZeroU64>("CHUNK_PLAYER_EGRESS_RATE")?
            .map_or(defaults.player_egress_bytes_per_second, NonZeroU64::get),
    })
}

/// Reads `CHUNK_CONNECTION_TIMEOUT_SECONDS`, from 1 to [`MAX_CONNECTION_TIMEOUT_SECONDS`].
fn connection_timeout() -> io::Result<Option<Duration>> {
    optional::<u64>("CHUNK_CONNECTION_TIMEOUT_SECONDS")?
        .map(|seconds| {
            if (1..=MAX_CONNECTION_TIMEOUT_SECONDS).contains(&seconds) {
                Ok(Duration::from_secs(seconds))
            } else {
                Err(io::Error::other(format!(
                    "CHUNK_CONNECTION_TIMEOUT_SECONDS must be between 1 and {MAX_CONNECTION_TIMEOUT_SECONDS}"
                )))
            }
        })
        .transpose()
}

/// A bound gateway: its player listener, and its health listener if configured.
pub struct Gateway {
    proxy: Proxy,
    health: Option<TcpListener>,
    routes: Arc<ManagementRoutes>,
    management: Client,
}

impl Gateway {
    /// # Errors
    /// Reports configuration and bind errors.
    pub async fn bind(config: Config) -> io::Result<Self> {
        let management = Client::new(&config.management_url).with_token(&config.token);
        let routes = Arc::new(ManagementRoutes::new(management.clone(), config.id, config.proxy.limits));
        let proxy = Proxy::bind(config.bind, crate::Config { routes: routes.clone(), ..config.proxy }).await?;
        let health = match config.health_bind {
            Some(address) => {
                let health = TcpListener::bind(address).await?;
                tracing::info!(address = %health.local_addr()?, "serving readiness");
                Some(health)
            }
            None => None,
        };
        Ok(Self { proxy, health, routes, management })
    }

    /// # Errors
    /// Reports a listener whose address cannot be read.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.proxy.local_addr()
    }

    /// The HTTP listener's address, if configured.
    /// # Errors
    /// Reports a listener whose address cannot be read.
    pub fn http_addr(&self) -> io::Result<Option<SocketAddr>> {
        self.proxy.http_addr()
    }

    /// The health listener's address, if configured.
    /// # Errors
    /// Reports a listener whose address cannot be read.
    pub fn health_addr(&self) -> io::Result<Option<SocketAddr>> {
        self.health.as_ref().map(TcpListener::local_addr).transpose()
    }

    /// A handle that starts this gateway's drain.
    #[must_use]
    pub fn drain(&self) -> Drain {
        self.proxy.drain()
    }

    /// Follows management's routes and serves players, whose connections wait until the first routes load, until a drain
    /// ends: `/ready` fails once it starts, and players leave for other gateways.
    /// # Errors
    /// None: accept failures are retried, and a failed connection closes only itself.
    pub async fn run(self) -> io::Result<()> {
        let Self { proxy, health, routes, management } = self;
        let drain = proxy.drain();
        let mut background = tokio::task::JoinSet::new();
        background.spawn({
            let routes = routes.clone();
            async move { routes.watch().await }
        });
        background.spawn(report(management, proxy.reports()));
        if let Some(listener) = health {
            let (routes, drain) = (routes.clone(), drain.clone());
            background.spawn(health::serve(listener, Arc::new(move || routes.loaded() && drain.ready())));
        }
        tokio::select! {
            () = routes.load() => {}
            () = drain.started() => {}
        }
        let served = proxy.run(std::future::pending()).await;
        background.shutdown().await;
        served
    }
}

/// Reports the statuses the gateway answered every [`REPORT_EVERY`]. Statuses management didn't take are reported
/// again once answered again.
async fn report(management: Client, reports: Arc<Reports>) -> Infallible {
    let mut tick = tokio::time::interval(REPORT_EVERY);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        for batch in reports.take().chunks(REPORT_BATCH) {
            let statuses = batch
                .iter()
                .map(|status| v1::HostnameStatus {
                    environment_id: status.environment.clone(),
                    hostname: status.hostname.clone(),
                    status_json: status.json.clone(),
                })
                .collect();
            let request = v1::GatewayServiceReportStatusRequest { statuses };
            let reported = tokio::time::timeout(REPORT_TIMEOUT, management.report_gateway_status(&request)).await;
            if !matches!(reported, Ok(Ok(_))) {
                tracing::warn!(count = batch.len(), "server-list statuses not reported");
                reports.forget(batch);
            }
        }
    }
}
