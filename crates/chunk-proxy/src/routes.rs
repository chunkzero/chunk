//! Where a connection goes: the route its handshake hostname resolves to, which names an environment and how to reach
//! its core and machines.

use std::{
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    io,
    net::IpAddr,
    num::NonZeroUsize,
    pin::Pin,
    sync::Arc,
};

use chunk_contract::HttpRoute;
use tokio::sync::watch;

/// The ID core knows a gateway by, which names the claims it holds, and the credential core accepts for it.
#[derive(Clone)]
pub struct GatewayCredential {
    pub id: String,
    pub credential: String,
}

/// How one environment's connections reach it through this gateway.
#[derive(Clone)]
pub struct Route {
    /// The environment, whose tenant holds these connections.
    pub environment: String,
    /// Core's endpoint, `http://<private address>:<port>`, while it serves; `None` while the environment sleeps.
    pub core: Option<String>,
    /// This gateway's identity in the environment's core.
    pub gateway: GatewayCredential,
    /// The machines whose player listeners this gateway may dial for the environment.
    pub machines: MachineAddresses,
    /// Replaces the gateway's default limits for the environment.
    pub limits: Option<Limits>,
    /// What pings and HTTP requests get while the environment has no core.
    pub sleeping: Sleeping,
}

/// How an environment without core answers pings and HTTP requests.
#[derive(Clone, Debug, Default)]
pub struct Sleeping {
    /// Whether it sleeps, rather than starts or stops.
    pub asleep: bool,
    /// Whether a ping wakes it.
    pub wake_on_ping: bool,
    /// The status JSON a gateway answered for this hostname while it was awake.
    pub status: Option<Arc<str>>,
    /// The HTTP routes it wakes for.
    pub http: Arc<BTreeMap<String, HttpRoute>>,
}

impl fmt::Debug for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Route")
            .field("environment", &self.environment)
            .field("core", &self.core)
            .field("gateway", &self.gateway.id)
            .finish_non_exhaustive()
    }
}

/// The machine addresses of an environment's route as it is now, which follow later changes to the route.
#[derive(Clone)]
pub(crate) struct Machines(watch::Receiver<MachineAddresses>);

impl Machines {
    /// Addresses that never change.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fixed(addresses: MachineAddresses) -> Self {
        Self(watch::channel(addresses).1)
    }

    pub(crate) fn following(addresses: watch::Receiver<MachineAddresses>) -> Self {
        Self(addresses)
    }

    pub(crate) fn current(&self) -> MachineAddresses {
        self.0.borrow().clone()
    }
}

/// The addresses a gateway may dial for an environment's sessions. Every one is private, whatever the list says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MachineAddresses {
    /// Any private address, for an environment whose machines this gateway doesn't know.
    #[default]
    Private,
    /// Only these addresses.
    Only(Arc<[IpAddr]>),
}

impl MachineAddresses {
    /// Whether the gateway may dial `address`.
    #[must_use]
    pub fn allows(&self, address: IpAddr) -> bool {
        let address = address.to_canonical();
        chunk_service::net::private(address)
            && match self {
                Self::Private => true,
                Self::Only(addresses) => addresses.iter().any(|allowed| allowed.to_canonical() == address),
            }
    }
}

/// What one environment may use of a gateway.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Open connections, pings included.
    pub connections: NonZeroUsize,
    /// Logins between their handshake and the end of authentication.
    pub authenticating: NonZeroUsize,
    /// Logins started per second, with a burst of as many.
    pub logins_per_second: u32,
    /// Bytes sent to all of the environment's clients per second, with a burst of as many.
    pub egress_bytes_per_second: u64,
    /// Bytes sent to one client per second, with a burst of as many.
    pub player_egress_bytes_per_second: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: NonZeroUsize::new(1024).unwrap(),
            authenticating: NonZeroUsize::new(64).unwrap(),
            logins_per_second: 50,
            egress_bytes_per_second: 128 * 1024 * 1024,
            player_egress_bytes_per_second: 4 * 1024 * 1024,
        }
    }
}

/// Routes by normalised hostname, and the route any other hostname takes.
#[derive(Clone, Default)]
pub struct RouteTable {
    hosts: Arc<HashMap<String, Route>>,
    any: Option<Arc<Route>>,
}

impl RouteTable {
    /// Routes each hostname to its route; other hostnames have none.
    #[must_use]
    pub fn new(routes: impl IntoIterator<Item = (String, Route)>) -> Self {
        let hosts = routes.into_iter().map(|(host, route)| (normalize(&host), route)).collect();
        Self { hosts: Arc::new(hosts), any: None }
    }

    /// Routes every hostname to `route`.
    #[must_use]
    pub fn any(route: Route) -> Self {
        Self { hosts: Arc::default(), any: Some(Arc::new(route)) }
    }

    /// The route the handshake hostname `host` takes.
    #[must_use]
    pub fn resolve(&self, host: &str) -> Option<&Route> {
        self.hosts.get(&normalize(host)).or(self.any.as_deref())
    }

    /// The route of `environment`, whatever its hostname.
    #[must_use]
    pub fn environment(&self, environment: &str) -> Option<&Route> {
        self.hosts.values().chain(self.any.as_deref()).find(|route| route.environment == environment)
    }
}

/// `host` as clients' handshakes name it, without the suffixes mod loaders and forwarding setups append, a port, a
/// trailing dot, or case.
#[must_use]
pub fn normalize(host: &str) -> String {
    let host = host.split('\0').next().unwrap_or_default();
    let host = match host.rsplit_once(':') {
        Some((name, port)) if !name.contains(':') && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            name
        }
        _ => host,
    };
    host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
}

/// A future a [`RouteSource`] returns.
pub type Pending<'a> = Pin<Box<dyn Future<Output = io::Result<()>> + Send + 'a>>;

/// Why a sleeping environment is woken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeReason {
    /// A player the gateway authenticated logs in.
    Login,
    /// A server-list ping, for an environment whose pings wake it.
    Ping,
    /// An HTTP request that one of its routes answers.
    Http,
}

/// Where a gateway's routes come from.
pub trait RouteSource: Send + Sync {
    /// The current routes, which change as environments wake, sleep, move or change limits.
    fn routes(&self) -> watch::Receiver<RouteTable>;

    /// Asks for sleeping `environment` to wake. Its route lists core once it serves.
    fn wake(&self, environment: &str, reason: WakeReason) -> Pending<'_>;
}

/// Routes that never change, of environments that never sleep.
pub struct StaticRoutes(watch::Sender<RouteTable>);

impl StaticRoutes {
    #[must_use]
    pub fn new(table: RouteTable) -> Self {
        Self(watch::Sender::new(table))
    }
}

#[cfg(test)]
impl StaticRoutes {
    pub(crate) fn replace(&self, table: RouteTable) {
        self.0.send_replace(table);
    }
}

impl RouteSource for StaticRoutes {
    fn routes(&self) -> watch::Receiver<RouteTable> {
        self.0.subscribe()
    }

    fn wake(&self, _: &str, _: WakeReason) -> Pending<'_> {
        Box::pin(std::future::ready(Err(io::Error::new(io::ErrorKind::Unsupported, "static routes never sleep"))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(environment: &str) -> Route {
        Route {
            environment: environment.into(),
            core: None,
            gateway: GatewayCredential { id: "gateway".into(), credential: String::new() },
            machines: MachineAddresses::Private,
            limits: None,
            sleeping: Sleeping::default(),
        }
    }

    #[test]
    fn normalises_hostnames() {
        for (address, hostname) in [
            ("Play.Example.COM.", "play.example.com"),
            ("play.example.com:25565", "play.example.com"),
            ("PLAY.example.com\x00203.0.113.7\x00uuid", "play.example.com"),
            ("play.example.com.:25565\0FML2\0", "play.example.com"),
            ("2001:db8::1", "2001:db8::1"),
        ] {
            assert_eq!(normalize(address), hostname, "{address:?}");
        }
    }

    #[test]
    fn resolves_normalised_hostnames_then_the_catch_all() {
        let table = RouteTable::new([("Play.Example.com".into(), route("a"))]);
        assert_eq!(table.resolve("play.example.com.\0FML3\0").unwrap().environment, "a");
        assert!(table.resolve("other.example.com").is_none());
        let table = RouteTable::any(route("b"));
        assert_eq!(table.resolve("anything").unwrap().environment, "b");
    }

    #[test]
    fn machine_addresses_allow_only_private_listed_ones() {
        let only = MachineAddresses::Only(["10.0.0.5".parse().unwrap(), "8.8.8.8".parse().unwrap()].into());
        assert!(only.allows("::ffff:10.0.0.5".parse().unwrap()));
        assert!(!only.allows("10.0.0.6".parse().unwrap()));
        assert!(!only.allows("8.8.8.8".parse().unwrap()));
        assert!(MachineAddresses::Private.allows("10.0.0.6".parse().unwrap()));
        assert!(!MachineAddresses::Private.allows("8.8.8.8".parse().unwrap()));
    }
}
