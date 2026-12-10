//! The environments this gateway serves, each a tenant: its connections, its limits, and its link to core. A tenant is
//! created by its first connection and closes once it has held no connection and no claim for [`IDLE`], or once its
//! route names another core.

mod deployment;
mod link;
mod tenant;

#[cfg(test)]
mod tests;

pub(super) use tenant::Tenant;

use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use chunk_service::Busy;
use tokio::{
    sync::watch,
    time::{Instant, sleep},
};

use crate::{Limits, Reports, Route, RouteSource, RouteTable};

/// How long a tenant holds no connection and no claim before it closes.
const IDLE: Duration = Duration::from_secs(60);
/// How often tenants are checked for idleness.
const SWEEP_EVERY: Duration = Duration::from_secs(5);
/// How long after its link failed an environment takes no connection.
const COOLDOWN: Duration = Duration::from_secs(5);

pub(super) struct Tenants {
    idle: Duration,
    source: Arc<dyn RouteSource>,
    routes: watch::Receiver<RouteTable>,
    defaults: Limits,
    reports: Arc<Reports>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    tenants: HashMap<String, Arc<Tenant>>,
    /// When each environment whose link failed takes connections again.
    cooling: HashMap<String, Instant>,
}

/// Why a connection to an environment was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// The environment holds as many connections as its limit allows.
    Full,
    /// The environment's link failed moments ago.
    Unavailable,
}

impl Refusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Full => "This server is full.",
            Self::Unavailable => "Server temporarily unavailable",
        }
    }
}

/// A connection to a tenant, which it counts until this drops.
pub(super) struct Entered {
    pub tenant: Arc<Tenant>,
    _busy: Busy,
}

impl Tenants {
    pub fn new(source: Arc<dyn RouteSource>, defaults: Limits, reports: Arc<Reports>) -> Arc<Self> {
        let routes = source.routes();
        Arc::new(Self { idle: IDLE, source, routes, defaults, reports, state: Mutex::default() })
    }

    /// Tenants that close once idle for `idle`.
    #[cfg(test)]
    fn idling(source: Arc<dyn RouteSource>, idle: Duration) -> Arc<Self> {
        let routes = source.routes();
        Arc::new(Self {
            idle,
            source,
            routes,
            defaults: Limits::default(),
            reports: Arc::default(),
            state: Mutex::default(),
        })
    }

    /// The route handshake hostname `host` takes.
    pub fn resolve(&self, host: &str) -> Option<Route> {
        self.routes.borrow().resolve(host).cloned()
    }

    /// Counts a connection to `route`'s environment, creating its tenant for the first.
    pub fn enter(&self, route: &Route) -> Result<Entered, Refusal> {
        let mut state = self.lock();
        let now = Instant::now();
        if state.cooling.get(&route.environment).is_some_and(|until| *until > now) {
            return Err(Refusal::Unavailable);
        }
        let tenant = state
            .tenants
            .entry(route.environment.clone())
            .or_insert_with(|| Arc::new(Tenant::new(route, self.defaults)))
            .clone();
        let busy = tenant.enter().ok_or(Refusal::Full)?;
        Ok(Entered { tenant, _busy: busy })
    }

    /// Closes idle tenants and tenants whose routes moved, for as long as it runs.
    pub async fn maintain(&self) -> ! {
        tokio::select! {
            never = self.sweep() => never,
            never = self.follow() => never,
        }
    }

    /// Closes each tenant whose environment's route now names another core or credential, or no longer exists, telling
    /// its core the gateway is leaving. The next connection links a new tenant. The rest take the machines their
    /// routes list.
    async fn follow(&self) -> ! {
        let mut routes = self.source.routes();
        loop {
            if routes.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
            let table = routes.borrow_and_update().clone();
            let mut moved = Vec::new();
            self.lock().tenants.retain(|environment, tenant| {
                let keep = table.environment(environment).is_some_and(|route| tenant.follows(route));
                if !keep {
                    moved.push(tenant.clone());
                }
                keep
            });
            for tenant in moved {
                tracing::info!(environment = %tenant.environment, "closing a tenant whose route moved");
                tokio::spawn(tenant.close(true));
            }
        }
    }

    /// Closes each tenant idle for [`IDLE`], telling its core the gateway is leaving.
    async fn sweep(&self) -> ! {
        loop {
            sleep(SWEEP_EVERY.min(self.idle / 2)).await;
            let now = Instant::now();
            let mut idle = Vec::new();
            {
                let mut state = self.lock();
                state.cooling.retain(|_, until| *until > now);
                state.tenants.retain(|_, tenant| {
                    let keep = tenant.idle_for(now) < self.idle;
                    if !keep {
                        idle.push(tenant.clone());
                    }
                    keep
                });
            }
            for tenant in idle {
                tracing::info!(environment = %tenant.environment, "closing idle tenant");
                tokio::spawn(tenant.close(true));
            }
        }
    }

    /// Closes every tenant, telling each core the gateway is leaving.
    pub async fn close(&self) {
        let tenants: Vec<_> = self.lock().tenants.drain().map(|(_, tenant)| tenant).collect();
        let closing = tenants.into_iter().map(|tenant| tokio::spawn(tenant.close(true)));
        for closed in closing.collect::<Vec<_>>() {
            if let Err(error) = closed.await {
                tracing::error!(%error, "tenant close failed");
            }
        }
    }

    /// Removes `tenant`, whose link failed, and refuses its environment's connections for a while.
    fn failed(&self, tenant: &Arc<Tenant>) {
        let mut state = self.lock();
        if state.tenants.get(&tenant.environment).is_some_and(|current| Arc::ptr_eq(current, tenant)) {
            state.tenants.remove(&tenant.environment);
        }
        state.cooling.insert(tenant.environment.clone(), Instant::now() + COOLDOWN);
    }

    /// The route of `environment` as it is now.
    fn route(&self, environment: &str) -> io::Result<Route> {
        self.routes
            .borrow()
            .environment(environment)
            .cloned()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "environment no longer routed here"))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}
