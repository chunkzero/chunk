//! The gateway: owns player sockets, serves status, authenticates login, and hosts a packet-simulated limbo. One gateway
//! serves many environments, each a tenant of its own, which the route of a connection's hostname names. The
//! `chunk-gateway` binary ([`gateway`]) follows management's routes; `chunk dev` routes every hostname to its one core.

#[cfg(feature = "mc-26-2")]
mod command_tree;

#[cfg(feature = "mc-26-2")]
mod server;
#[cfg(feature = "mc-26-2")]
pub use server::{Drain, Proxy};

#[cfg(feature = "mc-26-2")]
pub mod gateway;

#[cfg(feature = "bench-support")]
#[doc(hidden)]
pub use server::benchmark;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub use server::testing;

#[cfg(not(feature = "mc-26-2"))]
mod disabled;
mod reports;
mod routes;
mod trusted_proxies;
#[cfg(not(feature = "mc-26-2"))]
pub use disabled::{Drain, Proxy};
pub use reports::{Reports, Status};
pub use routes::{
    GatewayCredential, Limits, MachineAddresses, Pending, Route, RouteSource, RouteTable, Sleeping, StaticRoutes,
    WakeReason, normalize,
};
pub use trusted_proxies::TrustedProxies;

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

/// The longest login deadline, in seconds; a larger one could overflow the deadline's `Instant`.
pub const MAX_CONNECTION_TIMEOUT_SECONDS: u64 = 3600;

/// Limits for login and configuration, and the server-list response.
#[derive(Clone)]
pub struct Config {
    /// The environments this gateway serves. Without routes, status answers with `motd` and logins wait in limbo.
    pub routes: Option<Arc<dyn RouteSource>>,
    pub motd: String,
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
}

impl Default for Config {
    fn default() -> Self {
        Self {
            routes: None,
            motd: "chunk — sessions coming soon".into(),
            max_connections: NonZeroUsize::new(1024).unwrap(),
            limits: Limits::default(),
            connection_timeout: Duration::from_secs(10),
            compression_threshold: Some(256),
            configuration_timeout: Duration::from_secs(300),
            offline_logins: false,
            trusted_proxies: TrustedProxies::default(),
        }
    }
}
