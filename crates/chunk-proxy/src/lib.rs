//! Owns player sockets, serves status, authenticates login, and hosts a packet-simulated limbo. One gateway serves
//! many environments, each a tenant of its own, which the route of a connection's hostname names.

#[cfg(feature = "mc-26-2")]
mod command_tree;

#[cfg(feature = "mc-26-2")]
mod server;
#[cfg(feature = "mc-26-2")]
pub use server::{Drain, Proxy};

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
mod trusted_edges;
#[cfg(not(feature = "mc-26-2"))]
pub use disabled::{Drain, Proxy};
pub use reports::Reports;
pub use routes::{
    GatewayCredential, Limits, MachineAddresses, Pending, Route, RouteSource, RouteTable, StaticRoutes, normalize,
};
pub use trusted_edges::TrustedEdges;

use std::{num::NonZeroUsize, sync::Arc, time::Duration};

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
    /// Deadline for configuration waiting and for the subsequent registry exchange.
    pub configuration_timeout: Duration,
    /// Accepts logins without encryption or Mojang verification, as vanilla offline mode does. Local testing only.
    pub offline_logins: bool,
    /// Edges whose connections name the player with a PROXY protocol v2 header.
    pub trusted_edges: TrustedEdges,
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
            trusted_edges: TrustedEdges::default(),
        }
    }
}
