//! Routes streamed from management's `GatewayService.WatchRoutes`, and wakes through its `Wake`.

use std::{collections::HashMap, convert::Infallible, io, net::IpAddr, num::NonZeroUsize, sync::Arc, time::Duration};

use chunk_contract::{HttpMethod, HttpRoute};
use chunk_management::{
    Client,
    v1::{self, SleepingPingMode, WakeOutcome, WatchRoutesRequest, WatchRoutesResponse},
};
use tokio::sync::watch;

use crate::{
    GatewayCredential, Limits, MachineAddresses, Pending, Route, RouteSource, RouteTable, Sleeping, WakeReason,
};

/// How long management has to start the stream, or to finish refusing it.
const ESTABLISH: Duration = Duration::from_secs(10);
/// Management sends a keepalive every 30 s; a stream silent for this long is dead.
const STALLED: Duration = Duration::from_secs(75);
const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const WAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// The routes management streams to this gateway. The last table stays in use while management is unreachable.
pub struct ManagementRoutes {
    client: Client,
    gateway: String,
    /// Fill the limits a route leaves unset.
    defaults: Limits,
    table: watch::Sender<RouteTable>,
    /// Whether management has sent the table at least once.
    loaded: watch::Sender<bool>,
}

impl ManagementRoutes {
    /// Routes for gateway `gateway` from `client`, once [`Self::watch`] runs.
    #[must_use]
    pub fn new(client: Client, gateway: String, defaults: Limits) -> Self {
        Self { client, gateway, defaults, table: watch::Sender::default(), loaded: watch::Sender::new(false) }
    }

    /// Whether management has sent the table at least once; it stays true while management is unreachable.
    #[must_use]
    pub fn loaded(&self) -> bool {
        *self.loaded.borrow()
    }

    /// Resolves once management has sent the table.
    pub async fn load(&self) {
        // The sender outlives this borrow, so waiting can't fail.
        let _ = self.loaded.subscribe().wait_for(|loaded| *loaded).await;
    }

    /// Follows `WatchRoutes` for as long as it runs, reconnecting with backoff.
    pub async fn watch(&self) -> Infallible {
        let mut backoff = MIN_BACKOFF;
        loop {
            match self.follow(&mut backoff).await {
                Ok(()) => tracing::warn!("route stream ended; reconnecting"),
                Err(error) => tracing::warn!(%error, "route stream failed; reconnecting"),
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }

    async fn follow(&self, backoff: &mut Duration) -> io::Result<()> {
        let request = WatchRoutesRequest { gateway_id: self.gateway.clone() };
        let mut stream = tokio::time::timeout(ESTABLISH, self.client.watch_routes(&request))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the route stream did not start"))?
            .map_err(io::Error::other)?;
        let mut routes = HashMap::new();
        let mut reset = false;
        loop {
            let message = tokio::time::timeout(STALLED, stream.message())
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no message or keepalive"))?
                .map_err(io::Error::other)?;
            let Some(update) = message else { return Ok(()) };
            if update.reset {
                *backoff = MIN_BACKOFF;
                reset = true;
                tracing::info!(routes = update.routes.len(), "routes loaded");
            } else if !reset {
                return Err(io::Error::other("the route stream did not start with every route"));
            }
            self.apply(&mut routes, update);
            self.table.send_replace(RouteTable::new(routes.clone()));
            self.loaded.send_replace(true);
        }
    }

    fn apply(&self, routes: &mut HashMap<String, Route>, update: WatchRoutesResponse) {
        if update.reset {
            routes.clear();
        }
        for hostname in &update.removed_hostnames {
            routes.remove(hostname);
        }
        for route in update.routes {
            let hostname = route.hostname.clone();
            routes.insert(hostname, self.route(route));
        }
    }

    /// `route` as this gateway takes it. A core endpoint that isn't `http://` is taken as none.
    fn route(&self, route: v1::Route) -> Route {
        let wake_on_ping = route.sleeping_ping() == SleepingPingMode::Wake;
        let core = Some(route.core_endpoint).filter(|endpoint| {
            let valid = endpoint.starts_with("http://");
            if !valid && !endpoint.is_empty() {
                tracing::warn!(environment = route.environment_id, endpoint, "ignoring a core endpoint");
            }
            valid
        });
        let machines = route.machine_addresses.iter().filter_map(|address| address.parse::<IpAddr>().ok()).collect();
        let sleeping = Sleeping {
            asleep: route.asleep,
            wake_on_ping,
            status: Some(route.cached_status_json).filter(|json| !json.is_empty()).map(Into::into),
            http: Arc::new(route.http_routes.into_iter().filter_map(http_route).collect()),
        };
        Route {
            core,
            gateway: GatewayCredential { id: self.gateway.clone(), credential: route.credential },
            machines: MachineAddresses::Only(machines),
            limits: route.limits.map(|limits| self.limits(&limits)),
            sleeping,
            environment: route.environment_id,
        }
    }

    /// `limits` over the gateway's defaults, which fill each field left zero.
    fn limits(&self, limits: &v1::RouteLimits) -> Limits {
        let count = |value: u32, default: NonZeroUsize| {
            usize::try_from(value).ok().and_then(NonZeroUsize::new).unwrap_or(default)
        };
        let rate = |value: u64, default: u64| if value == 0 { default } else { value };
        let defaults = self.defaults;
        Limits {
            connections: count(limits.connections, defaults.connections),
            authenticating: count(limits.authenticating, defaults.authenticating),
            logins_per_second: if limits.logins_per_second == 0 {
                defaults.logins_per_second
            } else {
                limits.logins_per_second
            },
            egress_bytes_per_second: rate(limits.egress_bytes_per_second, defaults.egress_bytes_per_second),
            player_egress_bytes_per_second: rate(
                limits.player_egress_bytes_per_second,
                defaults.player_egress_bytes_per_second,
            ),
        }
    }
}

/// A route and its name, unless its method is one this gateway doesn't know.
fn http_route(v1::HttpRoute { name, method, path }: v1::HttpRoute) -> Option<(String, HttpRoute)> {
    Some((name, HttpRoute { method: HttpMethod::parse(&method)?, path }))
}

impl RouteSource for ManagementRoutes {
    fn routes(&self) -> watch::Receiver<RouteTable> {
        self.table.subscribe()
    }

    fn wake(&self, environment: &str, reason: WakeReason) -> Pending<'_> {
        let reason = match reason {
            WakeReason::Login => v1::WakeReason::Login,
            WakeReason::Ping => v1::WakeReason::Ping,
            WakeReason::Http => v1::WakeReason::Http,
        };
        let request = v1::WakeRequest { environment_id: environment.to_owned(), reason: reason.into() };
        Box::pin(async move {
            let response = tokio::time::timeout(WAKE_TIMEOUT, self.client.wake(&request))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "management didn't answer the wake"))?
                .map_err(io::Error::other)?;
            match response.outcome() {
                WakeOutcome::Waking | WakeOutcome::Awake => Ok(()),
                WakeOutcome::Throttled => Err(io::Error::other("the environment's wake limit is reached")),
                WakeOutcome::Unspecified => Err(io::Error::other("management refused the wake")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_routes_with_their_core_machines_credential_and_limits() {
        let routes = ManagementRoutes::new(Client::new("http://127.0.0.1:1"), "gateway-1".into(), Limits::default());
        let route = routes.route(v1::Route {
            hostname: "play.example.com".into(),
            environment_id: "env_a".into(),
            core_endpoint: "http://10.0.0.2:25566".into(),
            machine_addresses: vec!["10.0.0.2".into(), "chunk-env-a-core".into(), "10.0.0.3".into()],
            credential: "machine/v1/env_a/gateway/gateway-1/mac".into(),
            limits: Some(v1::RouteLimits { connections: 10, ..v1::RouteLimits::default() }),
            ..v1::Route::default()
        });
        assert_eq!(route.core.as_deref(), Some("http://10.0.0.2:25566"));
        assert_eq!((route.gateway.id.as_str(), route.environment.as_str()), ("gateway-1", "env_a"));
        assert!(
            route.machines.allows("10.0.0.3".parse().unwrap()) && !route.machines.allows("10.0.0.4".parse().unwrap())
        );
        let limits = route.limits.unwrap();
        assert_eq!((limits.connections.get(), limits.authenticating), (10, Limits::default().authenticating));

        let asleep = routes.route(v1::Route {
            core_endpoint: "https://elsewhere".into(),
            asleep: true,
            sleeping_ping: SleepingPingMode::Wake.into(),
            ..v1::Route::default()
        });
        assert!(asleep.core.is_none() && asleep.sleeping.asleep && asleep.sleeping.wake_on_ping);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_on_a_stream_that_never_starts() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(format!("http://{}", listener.local_addr().unwrap()));
        let _silent = tokio::spawn(async move { listener.accept().await });
        let routes = ManagementRoutes::new(client, "gateway-1".into(), Limits::default());
        let error = routes.follow(&mut MIN_BACKOFF.clone()).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
