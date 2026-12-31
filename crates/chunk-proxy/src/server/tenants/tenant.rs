use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use chunk_service::{Activity, Busy};
use tokio::{
    sync::{Notify, OwnedSemaphorePermit, Semaphore, SemaphorePermit, watch},
    time::{Instant, sleep, timeout, timeout_at},
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFuture};

use super::{Tenants, link::Link};
use crate::{
    Limits, MachineAddresses, Route, WakeReason,
    server::{
        Retarget,
        limits::{Bucket, Metered},
        platform::{Platform, RPC_TIMEOUT},
    },
};

/// How often a tenant tells core how many connections it holds.
const ACTIVE_EVERY: Duration = Duration::from_secs(1);
/// How long a closing tenant waits for its connections to end and their claims to be withdrawn.
const CLOSE_WAIT: Duration = Duration::from_secs(10);
/// How long a status from the environment's hooks answers pings for its hostname, so ping floods don't reach core.
const STATUS_FRESH: Duration = Duration::from_secs(5);
/// HTTP requests the environment answers at once through this gateway.
const HTTP_REQUESTS: usize = 64;
/// HTTP requests an environment takes per second through this gateway, with a burst of as many.
const HTTP_REQUESTS_PER_SECOND: u64 = 100;
/// Hostnames whose statuses are kept.
const MAX_STATUSES: usize = 64;

/// One environment as this gateway serves it.
pub(in crate::server) struct Tenant {
    pub environment: String,
    limits: Limits,
    activity: Activity,
    arrived: Notify,
    authenticating: Arc<Semaphore>,
    logins: Mutex<Bucket>,
    egress: Arc<Mutex<Bucket>>,
    http: Semaphore,
    http_rate: Mutex<Bucket>,
    link: Mutex<Option<Arc<Link>>>,
    /// The machines the environment's route lists now.
    machines: watch::Sender<MachineAddresses>,
    /// The status packet last answered for each normalised hostname, and when.
    statuses: tokio::sync::Mutex<HashMap<String, (Instant, Vec<u8>)>>,
    closed: CancellationToken,
    idle_since: Mutex<Option<Instant>>,
}

impl Tenant {
    pub(super) fn new(route: &Route, defaults: Limits) -> Self {
        let limits = route.limits.unwrap_or(defaults);
        Self {
            environment: route.environment.clone(),
            limits,
            activity: Activity::default(),
            arrived: Notify::new(),
            authenticating: Arc::new(Semaphore::new(limits.authenticating.get())),
            logins: Mutex::new(Bucket::new(limits.logins_per_second.into())),
            egress: Bucket::shared(limits.egress_bytes_per_second),
            http: Semaphore::new(HTTP_REQUESTS),
            http_rate: Mutex::new(Bucket::new(HTTP_REQUESTS_PER_SECOND)),
            link: Mutex::default(),
            machines: watch::Sender::new(route.machines.clone()),
            statuses: tokio::sync::Mutex::default(),
            closed: CancellationToken::new(),
            idle_since: Mutex::default(),
        }
    }

    /// Counts a connection, unless the tenant holds as many as it may.
    pub(super) fn enter(&self) -> Option<Busy> {
        if self.activity.observe().in_flight >= self.limits.connections.get() {
            return None;
        }
        let busy = self.activity.begin();
        self.arrived.notify_one();
        *lock(&self.idle_since) = None;
        Some(busy)
    }

    /// How long the tenant has held no connection and no claim, as of `now`.
    pub(super) fn idle_for(&self, now: Instant) -> Duration {
        let claims = lock(&self.link).as_ref().is_some_and(|link| link.current.platform().holds_claims());
        let mut since = lock(&self.idle_since);
        if claims || self.activity.observe().in_flight > 0 {
            *since = None;
            return Duration::ZERO;
        }
        now.saturating_duration_since(*since.get_or_insert(now))
    }

    /// Resolves once the tenant closes, which ends its connections.
    pub fn closed(&self) -> WaitForCancellationFuture<'_> {
        self.closed.cancelled()
    }

    /// A place among the logins authenticating, within the login rate, or `None` when the tenant takes no more now.
    pub fn admit_login(&self) -> Option<OwnedSemaphorePermit> {
        let permit = self.authenticating.clone().try_acquire_owned().ok()?;
        lock(&self.logins).try_take().then_some(permit)
    }

    /// A place among the environment's HTTP requests, within their rate, or `None` when it takes no more now.
    pub fn admit_http(&self) -> Option<SemaphorePermit<'_>> {
        let permit = self.http.try_acquire().ok()?;
        lock(&self.http_rate).try_take().then_some(permit)
    }

    /// Limits what `stream` sends by the environment's egress rate and a player's.
    pub fn meter<S>(&self, stream: &mut Metered<S>) {
        stream.limit(self.egress.clone());
        stream.limit(Bucket::shared(self.limits.player_egress_bytes_per_second));
    }

    /// The machines the environment's route lists, as they change.
    pub(super) fn machines(&self) -> watch::Receiver<MachineAddresses> {
        self.machines.subscribe()
    }

    /// Whether the tenant can go on serving the environment by `route`: its link, if it has one, is to the core and
    /// with the credential `route` names. Takes the machines `route` lists.
    pub(super) fn follows(&self, route: &Route) -> bool {
        self.machines.send_if_modified(|machines| {
            let changed = *machines != route.machines;
            machines.clone_from(&route.machines);
            changed
        });
        lock(&self.link).as_ref().is_none_or(|link| link.serves(route))
    }

    /// The tenant's platform at its current deployment, once core serves the environment, claims other processes
    /// under this gateway's ID left open are withdrawing, and core named a deployment. A sleeping environment is woken
    /// for `wake`, and without one is `None`.
    pub async fn current(
        self: &Arc<Self>,
        tenants: &Arc<Tenants>,
        wake: Option<WakeReason>,
    ) -> io::Result<Option<Retarget>> {
        let link = match (self.link(tenants)?, wake) {
            (Some(link), _) => link,
            (None, Some(reason)) => self.wake(tenants, reason).await?,
            (None, None) => return Ok(None),
        };
        self.ready(&link).await.map(Some)
    }

    /// The platform at the current deployment, once `link` is ready for logins.
    async fn ready(&self, link: &Link) -> io::Result<Retarget> {
        tokio::select! {
            ready = link.ready() => ready.map(|()| link.current.clone()),
            () = self.closed() => Err(unavailable()),
        }
    }

    /// Wakes the sleeping environment, waiting until its route lists core.
    async fn wake(self: &Arc<Self>, tenants: &Arc<Tenants>, reason: WakeReason) -> io::Result<Arc<Link>> {
        let mut routes = tenants.source.routes();
        tracing::info!(environment = %self.environment, ?reason, "waking environment");
        tenants.source.wake(&self.environment, reason).await?;
        loop {
            if let Some(link) = self.link(tenants)? {
                return Ok(link);
            }
            tokio::select! {
                changed = routes.changed() => changed.map_err(|_| unavailable())?,
                () = self.closed() => return Err(unavailable()),
            }
        }
    }

    /// The tenant's platform at its current deployment, linking it now, without waiting for the link to be ready.
    #[cfg(feature = "test-support")]
    pub fn linked(self: &Arc<Self>, tenants: &Arc<Tenants>) -> io::Result<Option<Retarget>> {
        Ok(self.link(tenants)?.map(|link| link.current.clone()))
    }

    /// Starts the tenant's link when the environment's route lists core and it hasn't started.
    pub fn start(self: &Arc<Self>, tenants: &Arc<Tenants>) -> io::Result<()> {
        self.link(tenants).map(drop)
    }

    /// The tenant's link, started now when the environment's route lists core; `None` while it doesn't.
    fn link(self: &Arc<Self>, tenants: &Arc<Tenants>) -> io::Result<Option<Arc<Link>>> {
        let mut link = lock(&self.link);
        if let Some(link) = &*link {
            return Ok(Some(link.clone()));
        }
        if self.closed.is_cancelled() {
            return Err(unavailable());
        }
        let route = tenants.route(&self.environment)?;
        let Some(core) = &route.core else { return Ok(None) };
        let started = Link::start(tenants, self, &route, core)?;
        *link = Some(started.clone());
        Ok(Some(started))
    }

    /// The status packet for `host` from the environment's hooks, at most [`STATUS_FRESH`] old, or `None` while it
    /// has no core or isn't ready by `until`. A sleeping environment is woken first when `wake` is set.
    pub async fn status(
        self: &Arc<Self>,
        tenants: &Arc<Tenants>,
        host: &str,
        wake: bool,
        until: Instant,
    ) -> io::Result<Option<Vec<u8>>> {
        let link = match self.link(tenants)? {
            Some(link) => link,
            None if wake => match timeout_at(until, self.wake(tenants, WakeReason::Ping)).await {
                Ok(Ok(link)) => link,
                Ok(Err(error)) => {
                    tracing::debug!(environment = %self.environment, %error, "a ping didn't wake the environment");
                    return Ok(None);
                }
                Err(_) => return Ok(None),
            },
            None => return Ok(None),
        };
        let Ok(current) = timeout_at(until, self.ready(&link)).await else { return Ok(None) };
        let current = current?;
        let mut statuses = self.statuses.lock().await;
        let key = crate::normalize(host);
        if let Some((at, status)) = statuses.get(&key)
            && at.elapsed() < STATUS_FRESH
        {
            return Ok(Some(status.clone()));
        }
        let status = current.platform().status(host).await?;
        if statuses.len() >= MAX_STATUSES {
            statuses.clear();
        }
        statuses.insert(key, (Instant::now(), status.clone()));
        Ok(Some(status))
    }

    /// Ends the tenant's connections and link, waits for their claims to be withdrawn, and with `leaving`, tells core
    /// this gateway is leaving, which releases it at once.
    pub(super) async fn close(self: Arc<Self>, leaving: bool) {
        self.closed.cancel();
        let Some(link) = lock(&self.link).take() else { return };
        let ended = async {
            link.stopped().await;
            while self.activity.observe().in_flight > 0 {
                sleep(Duration::from_millis(50)).await;
            }
        };
        if timeout(CLOSE_WAIT, ended).await.is_err() {
            tracing::warn!(environment = %self.environment, "tenant connections outlived its close");
        }
        let platform = link.current.platform();
        platform.cleanup.close();
        if timeout(CLOSE_WAIT, platform.cleanup.wait()).await.is_err() {
            tracing::warn!(environment = %self.environment, "claim withdrawals outlived the tenant's close");
        }
        if !leaving {
            return;
        }
        let left = timeout(RPC_TIMEOUT, platform.active(0, true))
            .await
            .unwrap_or_else(|elapsed| Err(io::Error::other(elapsed)));
        if let Err(error) = left {
            tracing::debug!(environment = %self.environment, %error, "core didn't hear this gateway leave");
        }
    }

    /// Tells core how many connections the tenant holds every [`ACTIVE_EVERY`], and at once when one arrives after a
    /// report of none. Until core takes a report, one that came and went since the last report it took counts too.
    pub(super) async fn report(&self, platform: &Platform) -> ! {
        let (mut reported, mut idle) = (0, false);
        loop {
            let observed = self.activity.observe();
            let open = u32::try_from(observed.in_flight).unwrap_or(u32::MAX);
            let connections = open.max(u32::from(observed.changes != reported));
            match platform.active(connections, false).await {
                Ok(()) => (reported, idle) = (observed.changes, connections == 0),
                Err(error) => tracing::debug!(%error, "core didn't hear how many connections this gateway holds"),
            }
            if idle {
                tokio::select! {
                    () = sleep(ACTIVE_EVERY) => {}
                    () = self.arrived.notified() => {}
                }
            } else {
                sleep(ACTIVE_EVERY).await;
            }
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.is_cancelled()
    }
}

fn unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::ConnectionAborted, "the environment's link closed")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
