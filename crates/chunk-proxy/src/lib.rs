//! The gateway: owns player sockets, serves status, and authenticates login. One gateway
//! serves many environments, each a tenant of its own, which the route of a connection's hostname names. The
//! `chunk-gateway` binary ([`gateway`]) follows management's routes; `chunk dev` routes every hostname to its one core.

mod command_tree;

mod server;
pub use server::{Drain, Proxy};

pub mod gateway;

#[cfg(feature = "bench-support")]
#[doc(hidden)]
pub use server::benchmark;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use server::testing;

mod reports;
mod routes;
mod trusted_proxies;
pub use reports::{Reports, Status};
pub use routes::{
    GatewayCredential, Limits, MachineAddresses, Pending, Route, RouteSource, RouteTable, Sleeping, StaticRoutes,
    WakeReason, normalize,
};
pub use trusted_proxies::TrustedProxies;

use std::{net::SocketAddr, num::NonZeroUsize, sync::Arc, time::Duration};

/// The longest login deadline, in seconds; a larger one could overflow the deadline's `Instant`.
pub const MAX_CONNECTION_TIMEOUT_SECONDS: u64 = 3600;

/// What a gateway serves, and its limits for login and configuration.
#[derive(Clone)]
pub struct Config {
    /// The environments this gateway serves. The default routes none.
    pub routes: Arc<dyn RouteSource>,
    /// Where to serve the environments' HTTP routes, as plain HTTP/1.1; not served when unset.
    pub http_bind: Option<SocketAddr>,
    /// Open connections across every environment.
    pub max_connections: NonZeroUsize,
    /// What each environment may use, unless its route says otherwise.
    pub limits: Limits,
    /// Deadline for the entire exchange, including writes; not reset by traffic.
    pub connection_timeout: Duration,
    /// Uncompressed packet size at which zlib is enabled. None disables compression.
    pub compression_threshold: Option<usize>,
    /// Caps how long waiting for a session, loading packs and configuring each take. Their own limits, at most 105
    /// seconds, apply too.
    pub configuration_timeout: Duration,
    /// Accepts logins without encryption or Mojang verification, as vanilla offline mode does. Local testing only.
    pub offline_logins: bool,
    /// Load balancers whose connections name the player with a PROXY protocol v2 header.
    pub trusted_proxies: TrustedProxies,
    /// Lets another gateway of the same user listen on the same port of the same network namespace, as one replacing
    /// this one does (`SO_REUSEPORT`). Both must set it. Unix only.
    pub share_port: bool,
    /// How long a draining gateway waits for its players to move between sessions before it hands them off anyway.
    pub drain_cutoff: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            routes: Arc::new(StaticRoutes::new(RouteTable::default())),
            http_bind: None,
            max_connections: NonZeroUsize::new(1024).unwrap(),
            limits: Limits::default(),
            connection_timeout: Duration::from_secs(10),
            compression_threshold: Some(256),
            configuration_timeout: Duration::from_secs(300),
            offline_logins: false,
            trusted_proxies: TrustedProxies::default(),
            share_port: false,
            drain_cutoff: Duration::from_hours(12),
        }
    }
}
