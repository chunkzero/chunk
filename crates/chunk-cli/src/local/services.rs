use super::{Reporter, Settings, Staged, report::Destination};
use chunk_build::Release;
use chunk_contract::ControlConnection;
use chunk_environment::{Core, CoreConfig};
use chunk_proto::sync::v1::{MovePlayerArguments, MovePlayerResult, Node, OperatorPlayer, SessionDemand};
use std::{collections::BTreeMap, convert::Infallible, io, sync::Arc, time::Duration};
use tokio::{sync::watch, task::JoinHandle};
use tokio_util::sync::{CancellationToken, DropGuard};

/// The backend, control and proxy that outlive every release.
pub(super) struct Shared {
    core: Core,
    proxy: Option<Proxy>,
}

/// The gateway on the player port, which sends every player to this core.
struct Proxy {
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Proxy {
    async fn start(settings: &Settings, route: chunk_proxy::Route, reporter: &Reporter) -> io::Result<Self> {
        let defaults = chunk_proxy::Config::default();
        let routes = chunk_proxy::StaticRoutes::new(chunk_proxy::RouteTable::any(route));
        let config = chunk_proxy::Config {
            routes: Arc::new(routes),
            http_bind: Some(settings.http_bind),
            offline_logins: settings.offline_logins,
            connection_timeout: settings.connection_timeout.unwrap_or(defaults.connection_timeout),
            ..defaults
        };
        let proxy = chunk_proxy::Proxy::bind(settings.bind, config).await?;
        reporter.done("Proxy", settings.bind);
        if let Some(address) = proxy.http_addr()? {
            reporter.done("HTTP", format!("http://{address}"));
        }
        let stop = CancellationToken::new();
        let shutdown = stop.clone();
        let task = tokio::spawn(proxy.run(async move {
            shutdown.cancelled().await;
            Ok(())
        }));
        Ok(Self { stop, task })
    }

    async fn stop(self) -> io::Result<()> {
        self.stop.cancel();
        self.task.await.map_err(io::Error::other)?
    }
}

impl Shared {
    pub fn backend(&self) -> Option<chunk_backend::Backend> {
        self.core.backend()
    }

    /// Control's endpoint, for the proxy and for `chunk players` and `chunk nodes`.
    pub fn control_connection(&self) -> io::Result<&ControlConnection> {
        self.core.control_connection()
    }

    pub fn control(&self) -> io::Result<Arc<chunk_control::Control>> {
        self.core.control()
    }

    pub fn set_secrets(&self, secrets: chunk_backend::Secrets) {
        self.core.set_secrets(secrets);
    }

    /// Makes `bundle` resident beside earlier versions and waits until it is ready, retrying while the backend is busy.
    pub async fn deploy(&self, bundle: chunk_contract::Deployment) -> io::Result<()> {
        self.core.deploy(bundle).await
    }

    /// Makes `version` control's current release, whose JVMs launch from its release directory, and which the proxy
    /// routes later player connections to. Earlier releases keep their sessions.
    pub fn activate(&self, version: &Version) -> io::Result<()> {
        self.core.activate(version.control.clone(), chunk_control::DrainPolicy::default())
    }

    /// Whether the backend or proxy stopped.
    pub fn failed(&self) -> bool {
        self.core.failed() || self.proxy.as_ref().is_some_and(|proxy| proxy.task.is_finished())
    }

    pub fn control_failed(&self) -> bool {
        self.core.control_failed()
    }

    /// Closes player connections first so releases can stop without new arrivals.
    pub async fn stop_proxy(&mut self) -> io::Result<()> {
        match self.proxy.take() {
            Some(proxy) => proxy.stop().await.inspect_err(|error| tracing::error!(%error, "proxy shutdown failed")),
            None => Ok(()),
        }
    }

    /// Stops every JVM, then control, retrying until each JVM has confirmed its exit, however long that takes. The
    /// host and backend stay until then.
    pub async fn stop_control(&mut self, reporter: &Reporter) -> io::Result<()> {
        self.core.stop_control(waiting(reporter)).await
    }

    pub async fn stop(mut self, reporter: &Reporter) -> io::Result<()> {
        let mut result = self.stop_proxy().await;
        if let Err(error) = self.core.stop(waiting(reporter)).await {
            result = Err(error);
        }
        result
    }
}

/// Tells the user that stopping waits for the JVMs.
fn waiting(reporter: &Reporter) -> impl Fn() {
    move || reporter.running("Stop", "waiting for JVMs to stop")
}

/// One deployment version: its release, its backend version, and its release in control.
pub(super) struct Version {
    pub release: Release,
    pub deployment: String,
    pub destinations: Vec<Destination>,
    control: chunk_control::Release,
    /// Its Blood apps run newer code than the release has.
    pub swapped: bool,
}

impl Version {
    /// The ID of the asset revision the version pins.
    pub fn assets(&self) -> &str {
        &self.control.assets.revision_id
    }

    pub fn new(staged: Staged) -> Self {
        Self {
            destinations: destinations(staged.control.contracts.destinations.as_ref()),
            release: staged.release,
            deployment: staged.bundle.id,
            control: staged.control,
            swapped: false,
        }
    }
}

/// Starts the backend, control with its first release, and the proxy; on error, everything started is stopped.
pub(super) async fn start(settings: &Settings, staged: Staged, reporter: &Reporter) -> io::Result<(Shared, Version)> {
    reporter.running("Backend", "Opening the store");
    let bundle = settings.state.join("deployment.json");
    std::fs::write(&bundle, serde_json::to_vec(&staged.bundle).map_err(io::Error::other)?)?;
    std::fs::write(bundle.with_file_name("backend.wasm"), &staged.bundle.module)?;
    let config = CoreConfig {
        bundle: Some(bundle),
        environment: staged.control.deployment.environment.clone(),
        environment_name: settings.environment_name.clone(),
        secrets: staged.secrets.clone(),
        state: settings.state.clone(),
        control_record: settings.state.join("control").join("connection.json"),
        control_bind: settings.control_bind,
        core_bind: None,
        private_address: None,
        java: settings.java.clone(),
        assets: settings.assets.clone(),
        environment_token: None,
        // Starts over from an earlier session, first stopping any of its JVMs that still run.
        fresh: true,
        defers_retirement: false,
        replication: None,
        fork: None,
        executor: chunk_backend::Executor::InProcess,
        limits: chunk_environment::CoreLimits::default(),
    };
    let core = Core::start(config, || {
        reporter.done("Backend", "embedded");
        reporter.running("Control", settings.control_bind);
    })
    .await?;
    let mut shared = Shared { core, proxy: None };
    let version = Version::new(staged);
    if let Err(error) = shared.activate(&version) {
        return Err(abandon(error, shared, reporter).await);
    }
    if let Ok(connection) = shared.control_connection() {
        reporter.done("Control", &connection.endpoint);
    }
    reporter.running("Proxy", settings.bind);
    let proxy = match shared.core.route() {
        Ok(route) => Proxy::start(settings, route, reporter).await,
        Err(error) => Err(error),
    };
    match proxy {
        Ok(proxy) => shared.proxy = Some(proxy),
        Err(error) => return Err(abandon(error, shared, reporter).await),
    }
    Ok((shared, version))
}

async fn abandon(error: io::Error, shared: Shared, reporter: &Reporter) -> io::Error {
    if let Err(error) = shared.stop(reporter).await {
        tracing::error!(%error, "service shutdown failed");
    }
    error
}

/// Names `apps/arena/destinations/standard` as `arena/standard`.
fn destinations(manifest: Option<&chunk_contract::DestinationManifest>) -> Vec<Destination> {
    manifest
        .into_iter()
        .flat_map(|manifest| &manifest.entries)
        .map(|(id, policy)| Destination {
            name: id.strip_prefix("apps/").unwrap_or(id).replacen("/destinations/", "/", 1),
            demand: SessionDemand {
                key: policy.destination.key.clone(),
                session_type: policy.destination.session_type.clone(),
                machine_profile: policy.destination.machine_profile.clone(),
            },
        })
        .collect()
}

/// The nodes and players core reports, by host ID and by UUID.
#[derive(Clone)]
pub(super) struct Observed {
    pub nodes: BTreeMap<String, Node>,
    pub players: BTreeMap<String, OperatorPlayer>,
}

/// Follows core's `nodes` and `players` topics until the guard drops; `None` while core is unreachable. A broken
/// subscription starts over from a snapshot a second later.
pub(super) fn observe(connection: ControlConnection) -> (watch::Receiver<Option<Observed>>, DropGuard) {
    let (sender, receiver) = watch::channel(None);
    let stop = CancellationToken::new();
    let guard = stop.clone().drop_guard();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                result = follow(&connection, &sender) => {
                    let Err(error) = result;
                    tracing::debug!(%error, "operator topics interrupted");
                }
            }
            sender.send_replace(None);
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
        }
    });
    (receiver, guard)
}

/// Publishes each whole view of both topics until either subscription breaks.
async fn follow(connection: &ControlConnection, sender: &watch::Sender<Option<Observed>>) -> io::Result<Infallible> {
    let core = crate::core::Core::connect(connection).await?;
    let (mut nodes, mut players) = (core.follow("nodes").await?, core.follow("players").await?);
    let mut observed = Observed { nodes: nodes.next().await?.clone(), players: players.next().await?.clone() };
    loop {
        sender.send_replace(Some(observed.clone()));
        tokio::select! {
            view = nodes.next() => observed.nodes = view?.clone(),
            view = players.next() => observed.players = view?.clone(),
        }
    }
}

/// Queues a move of `player` to `demand` on their existing connection.
pub(super) async fn move_player(
    connection: &ControlConnection,
    player: String,
    demand: SessionDemand,
) -> io::Result<()> {
    let arguments = MovePlayerArguments { player, destination: Some(demand) };
    let operation = crate::core::operation(None);
    crate::core::Core::connect(connection)
        .await?
        .call::<MovePlayerResult>("move_player", &operation, &arguments)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
