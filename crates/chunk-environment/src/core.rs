mod aot;
mod archives;
mod runner;
mod sync;

pub(crate) use aot::AotCaches;
pub(crate) use archives::Archives;
pub use archives::ReleaseArchive;
pub use runner::{LaunchSpec, Launcher, READINESS, RELEASE_TIMEOUT, RunnerConfig};

use crate::{Running, limits::FileQuota};
use chunk_contract::ControlConnection;
use chunk_proxy::{GatewayCredential, MachineAddresses, Route};
use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, sync::oneshot};
use tokio_util::sync::CancellationToken;

/// How long a deployment waits for the backend to have room for it.
const SLOT_WAIT: Duration = Duration::from_mins(5);

pub struct CoreConfig {
    /// The backend deployment served first. Without one, the backend serves only the deployments it retained.
    pub bundle: Option<PathBuf>,
    pub environment: String,
    /// The environment's name, which selects the `[env.<name>.vars]` deployments read; unset, they read their
    /// top-level `[vars]` only.
    pub environment_name: Option<String>,
    /// The secrets actions read from the start, until [`Core::set_secrets`] replaces them.
    pub secrets: chunk_backend::Secrets,
    /// Holds the backend's store under `backend/`, control's credential and JVM files under `control/`, and the
    /// local gateway's ID.
    pub state: PathBuf,
    pub control_record: PathBuf,
    /// The core port, serving control and the sync protocol's `Core` service.
    pub control_bind: SocketAddr,
    /// Where other machines reach the sync protocol's `Core` service, from loopback or private peers only. Unset binds
    /// nothing.
    pub core_bind: Option<SocketAddr>,
    /// This machine's address on the environment's private network, where local JVMs serve players. It must be private.
    pub private_address: Option<IpAddr>,
    /// The Java executable local JVMs run with.
    pub java: PathBuf,
    /// The asset store JVMs read their deployment's assets from: local JVMs through the app directories materialized
    /// there, and remote runners blob by blob. Under management, core downloads each deployment's revision into it.
    pub assets: PathBuf,
    /// The token management issued the environment, whose SHA-256 keys machine and operator credentials. Without one,
    /// control's credential keys them.
    pub environment_token: Option<String>,
    /// Drops every control row and control's local files before serving, as when a local session starts over. The
    /// machines of every launch the previous control recorded for remote runners are stopped first, then local JVMs
    /// that outlived it. Only a core with a launcher can stop remote machines, so one without refuses to start while
    /// any are recorded, and so does a core whose stops aren't confirmed.
    pub fresh: bool,
    /// Whether the caller retires drained releases, as under management, rather than control itself.
    pub defers_retirement: bool,
    /// Where the log replicates; unset keeps it local only.
    pub replication: Option<chunk_store::Replication>,
    /// Where a fork's state comes from while neither the local database nor `replication` holds it yet. Needs
    /// `replication`.
    pub fork: Option<chunk_store::ForkSource>,
    /// Where the backend runs deployments' modules.
    pub executor: chunk_backend::Executor,
    pub limits: crate::CoreLimits,
}

/// The environment's backend and the control that writes through its store.
#[derive(Default)]
pub struct Core {
    backend: Option<Running>,
    handle: Option<chunk_backend::Backend>,
    /// How far the log's replication got; unset when replication is off.
    replication: Option<chunk_store::ReplicationProgress>,
    /// The environment core serves.
    environment: String,
    control: Option<Running>,
    host: Option<Arc<chunk_control::ProcessHost>>,
    /// Runs control's hosts in place of local JVMs.
    injected_host: Option<Arc<dyn chunk_control::Host>>,
    /// Runs control's hosts on machines a launcher starts, in place of local JVMs.
    runner: Option<Arc<runner::RunnerHost>>,
    /// Settles what an earlier core launched through `runner`.
    recovery: Option<tokio_util::task::AbortOnDropHandle<()>>,
    /// Keeps the environment's crons those of the current release.
    crons: Option<tokio_util::task::AbortOnDropHandle<()>>,
    authority: Option<chunk_control::server::Ready>,
    /// What every gateway last reported, and their leases.
    liveness: Arc<sync::Liveness>,
    /// The credential of a gateway serving this core alone, as `chunk dev` runs one.
    gateway: Option<GatewayCredential>,
    /// Derives gateway and JVM machines' credentials.
    issuer: Option<sync::Issuer>,
    /// The archives of the releases loaded from management.
    archives: Arc<Archives>,
    /// The AOT caches remote runners make, under `aot/` in the state directory.
    aot: Option<Arc<AotCaches>>,
    /// Where the asset store is.
    assets: PathBuf,
    limits: crate::CoreLimits,
}

impl Core {
    /// Starts the backend, calls `on_backend` once it serves, then starts control and derives the local gateway's
    /// credential for the gateway ID recorded in the state directory. On error, everything started is stopped.
    /// # Errors
    /// Reports an unreadable gateway ID, and backend and control startup errors.
    pub async fn start(config: CoreConfig, on_backend: impl FnOnce()) -> io::Result<Self> {
        Self::default().launch(config, on_backend).await
    }

    /// Starts core as [`Self::start`] does, with control running every host on `host` rather than as a local JVM.
    /// For benchmarks, whose synthetic hosts run in process.
    /// # Errors
    /// As [`Self::start`].
    #[doc(hidden)]
    pub async fn start_with_host(config: CoreConfig, host: Arc<dyn chunk_control::Host>) -> io::Result<Self> {
        Self { injected_host: Some(host), ..Self::default() }.launch(config, || {}).await
    }

    /// Starts core as [`Self::start`] does, with control running every host on a machine `runner`'s launcher starts,
    /// whose runner downloads its release from core.
    /// # Errors
    /// As [`Self::start`].
    pub async fn start_with_launcher(config: CoreConfig, runner: RunnerConfig) -> io::Result<Self> {
        let runner = Arc::new(runner::RunnerHost::new(&config.environment, runner));
        Self { runner: Some(runner), ..Self::default() }.launch(config, || {}).await
    }

    async fn launch(self, config: CoreConfig, on_backend: impl FnOnce()) -> io::Result<Self> {
        if let Some(address) = config.private_address.filter(|address| !chunk_service::net::private(*address)) {
            return Err(io::Error::other(format!("{address} is not a private address")));
        }
        let quota = config.limits.file_bytes().map(|bytes| FileQuota { state: config.state.clone(), bytes });
        let aot = Some(Arc::new(AotCaches::new(config.state.join("aot"), quota)));
        let mut core = Self {
            environment: config.environment.clone(),
            aot,
            assets: config.assets.clone(),
            limits: config.limits,
            ..self
        };
        let id = gateway_id(&config.state)?;
        let mut started = core.start_backend(&config).await;
        if started.is_ok() {
            on_backend();
            started = core.start_control(&config).await;
        }
        if started.is_ok() {
            started = core
                .gateway_credential(&id)
                .map(|credential| core.gateway = Some(GatewayCredential { credential, id }));
        }
        if let Err(error) = started {
            if let Err(error) = core.stop(|| {}).await {
                tracing::error!(%error, "service shutdown failed");
            }
            return Err(error);
        }
        Ok(core)
    }

    async fn start_backend(&mut self, config: &CoreConfig) -> io::Result<()> {
        let stop = CancellationToken::new();
        let (ready, started) = oneshot::channel();
        let opening = config.replication.as_ref().map(chunk_store::Replication::opening).unwrap_or_default();
        let backend = chunk_backend::server::Config {
            bundle: config.bundle.clone(),
            environment: config.environment.clone(),
            vars: config.environment_name.clone(),
            secrets: config.secrets.clone(),
            state: config.state.join("backend"),
            replication: config.replication.clone().map(|replication| config.limits.replication(replication)),
            fork: config.fork.clone(),
            executor: config.executor.clone(),
            memory: config.limits.memory_bytes(),
            database_bytes: config.limits.database_bytes(),
        };
        self.backend =
            Some(Running { task: tokio::spawn(chunk_backend::server::run(backend, ready, stop.clone())), stop });
        let ready = Running::ready(&mut self.backend, started, "backend", &opening).await?;
        self.handle = Some(ready.backend);
        self.replication = ready.replication;
        Ok(())
    }

    /// Starts control. When `fresh`, the previous control's files and discovery record are deleted once every remote
    /// machine and local JVM it launched has confirmed its exit.
    async fn start_control(&mut self, config: &CoreConfig) -> io::Result<()> {
        if config.fresh {
            // Only control's launch records name the remote machines an earlier core started, and stopping local
            // survivors drops them, so remote machines stop first.
            self.stop_remote_machines().await?;
            self.stop_survivors(config).await?;
            // The record names the previous control's credential, which is deleted with its files.
            if_present(fs::remove_file(&config.control_record))?;
            if_present(fs::remove_dir_all(config.state.join("control")))?;
        }
        self.stop_unrecorded_machines().await?;
        let listener = TcpListener::bind(config.control_bind).await?;
        let network = match config.core_bind {
            Some(bind) => Some(chunk_control::server::network_listener(bind).await?),
            None => None,
        };
        let host: Arc<dyn chunk_control::Host> = if let Some(host) = &self.injected_host {
            host.clone()
        } else if let Some(runner) = &self.runner {
            runner.clone()
        } else {
            let host = Arc::new(chunk_control::ProcessHost::new(host_config(config)));
            self.host = Some(host.clone());
            host
        };
        self.serve_control(config, listener, network, config.control_record.clone(), host).await?;
        if let (Some(runner), Some(ready), Some(issuer), Some(aot)) =
            (&self.runner, &self.authority, &self.issuer, &self.aot)
        {
            let endpoint = runner_endpoint(ready, config.private_address);
            runner.attach(&ready.control, issuer.clone(), endpoint, aot.clone());
            let runner = runner.clone();
            let recovery = tokio::spawn(async move { runner.recover().await });
            self.recovery = Some(tokio_util::task::AbortOnDropHandle::new(recovery));
        }
        if let Some(backend) = self.backend() {
            let crons = tokio::spawn(follow_crons(self.control()?, backend));
            self.crons = Some(tokio_util::task::AbortOnDropHandle::new(crons));
        }
        Ok(())
    }

    /// Stops the machines of every launch the previous control recorded for remote runners, which only this core's
    /// launcher can do.
    async fn stop_remote_machines(&self) -> io::Result<()> {
        let system = self.system()?;
        let recorded = tokio::task::spawn_blocking(move || chunk_control::recorded_launches(system));
        let hosts = recorded.await.map_err(io::Error::other)?.map_err(io::Error::other)?;
        if hosts.is_empty() {
            return Ok(());
        }
        let Some(runner) = &self.runner else {
            return Err(io::Error::other(format!(
                "not starting fresh: control records {} remote machines; start with the launcher that created them so \
                 core can release them",
                hosts.len()
            )));
        };
        let stopped = runner.stop_recorded(hosts).await;
        stopped.map_err(|error| io::Error::other(format!("not starting fresh: {error}")))
    }

    /// Stops each machine the launcher may have started whose launch control doesn't record, before control opens and
    /// its recovery begins.
    async fn stop_unrecorded_machines(&self) -> io::Result<()> {
        let Some(runner) = &self.runner else { return Ok(()) };
        let system = self.system()?;
        let recorded = tokio::task::spawn_blocking(move || chunk_control::recorded_launches(system));
        let recorded = recorded.await.map_err(io::Error::other)?.map_err(io::Error::other)?;
        runner.stop_unrecorded(&recorded).await
    }

    /// Stops the JVMs of the previous control that may still hold their launch locks, since only a control on its
    /// files can confirm they exited. Each re-attaches only at the endpoint its launch record names, or at the previous
    /// discovery record's endpoint when the record names none, so control serves there, waiting while another process
    /// holds that address. That record stays as it is until they have exited, as control publishes its own elsewhere.
    async fn stop_survivors(&mut self, config: &CoreConfig) -> io::Result<()> {
        let launches = Arc::new(chunk_control::ProcessHost::new(host_config(config)));
        let previous =
            chunk_service::read::<ControlConnection>(&config.control_record).ok().map(|record| record.endpoint);
        let mut waiting = false;
        loop {
            let endpoints = launches.unowned_endpoints().map_err(io::Error::other)?;
            if endpoints.is_empty() {
                return Ok(());
            }
            let known = survivor_bind(&endpoints, previous.as_deref())?;
            let bind = known.unwrap_or(config.control_bind);
            match TcpListener::bind(bind).await {
                Ok(listener) => {
                    if known.is_some() {
                        tracing::warn!(%bind, "stopping JVMs that outlived the previous control");
                    } else {
                        tracing::warn!(%bind, "stopping JVMs that outlived the previous control at an address they may not know");
                    }
                    let record = config.state.join("control").join("recovery.json");
                    // Local JVMs re-attach only to a process host, whatever host this core serves with.
                    self.host = Some(launches.clone());
                    self.serve_control(config, listener, None, record, launches.clone()).await?;
                    return self.stop_control(|| {}).await;
                }
                Err(error) => {
                    if !std::mem::replace(&mut waiting, true) {
                        tracing::warn!(%error, %bind, "JVMs that outlived the previous control re-attach only here; waiting for the address");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    async fn serve_control(
        &mut self,
        config: &CoreConfig,
        listener: TcpListener,
        network: Option<TcpListener>,
        record: PathBuf,
        host: Arc<dyn chunk_control::Host>,
    ) -> io::Result<()> {
        let backend = self.handle.clone().ok_or_else(|| io::Error::other("backend is not running"))?;
        let aot = self.aot.clone().ok_or_else(|| io::Error::other("core is not started"))?;
        let stop = CancellationToken::new();
        let (ready, started) = oneshot::channel();
        let control = chunk_control::server::Config {
            connection: record,
            state: config.state.join("control"),
            system: self.system()?,
            listener,
            network,
            control: chunk_control::Config {
                environment: config.environment.clone(),
                defers_retirement: config.defers_retirement,
            },
            host,
            fresh: config.fresh,
            services: Some(sync::services(
                backend,
                self.liveness.clone(),
                self.archives.clone(),
                aot,
                chunk_build::assets::Store::new(&config.assets),
                config.environment.clone(),
                config.environment_name.clone(),
                config.environment_token.clone(),
                config.private_address,
            )),
        };
        self.control =
            Some(Running { task: tokio::spawn(chunk_control::server::run(control, ready, stop.clone())), stop });
        let ready = Running::ready(&mut self.control, started, "control", &chunk_store::Opening::default()).await?;
        let token = config.environment_token.as_deref();
        self.issuer = Some(sync::Issuer::new(&config.environment, token, &ready.connection.token));
        self.authority = Some(ready);
        Ok(())
    }

    #[must_use]
    pub fn backend(&self) -> Option<chunk_backend::Backend> {
        self.handle.clone()
    }

    /// The environment store's system lane, which control writes through.
    fn system(&self) -> io::Result<chunk_backend::System> {
        self.handle
            .as_ref()
            .map(chunk_backend::Backend::system)
            .ok_or_else(|| io::Error::other("backend is not running"))
    }

    /// The log epoch the backend serves.
    /// # Errors
    /// Reports a stopped backend.
    pub fn epoch(&self) -> io::Result<u64> {
        Ok(self.system()?.epoch().0)
    }

    /// Whether every commit to the log is durable where the environment keeps it: in object storage when the log
    /// replicates, and otherwise on local disk, where each commit is synced before it is acknowledged.
    pub(crate) fn flushed(&self) -> bool {
        self.replication.as_ref().is_none_or(chunk_store::ReplicationProgress::flushed)
    }

    /// Committed log bytes not yet uploaded; unset when the log doesn't replicate.
    pub(crate) fn upload_lag(&self) -> Option<u64> {
        self.replication.as_ref().map(chunk_store::ReplicationProgress::lag)
    }

    /// Whether a gateway may hold connections: one reports some, or core hasn't heard from it lately, including one
    /// whose stream ended within its lease.
    pub(crate) fn gateways_active(&self) -> bool {
        self.liveness.active()
    }

    /// The player connections gateways last reported.
    pub(crate) fn gateway_connections(&self) -> u64 {
        self.liveness.connections()
    }

    fn authority(&self) -> io::Result<&chunk_control::server::Ready> {
        self.authority.as_ref().ok_or_else(|| io::Error::other("control is not running"))
    }

    /// # Errors
    /// Reports a stopped control.
    pub fn control_connection(&self) -> io::Result<&ControlConnection> {
        Ok(&self.authority()?.connection)
    }

    /// # Errors
    /// Reports a stopped control.
    pub fn control(&self) -> io::Result<Arc<chunk_control::Control>> {
        Ok(self.authority()?.control.clone())
    }

    /// The archive release `id` was loaded from, kept only for releases downloaded from management. Readers must check
    /// its bytes against its digest as they read.
    #[must_use]
    pub fn release_archive(&self, id: &str) -> Option<ReleaseArchive> {
        self.archives.get(id)
    }

    pub(crate) fn archives(&self) -> &Arc<Archives> {
        &self.archives
    }

    /// What releases, assets and control's files may take of the state directory.
    pub(crate) fn file_quota(&self) -> Option<u64> {
        self.limits.file_bytes()
    }

    /// The asset store JVMs read from.
    pub(crate) fn asset_store(&self) -> chunk_build::assets::Store {
        chunk_build::assets::Store::new(&self.assets)
    }

    /// Where the network listener serves, if `core_bind` configured one.
    #[must_use]
    pub fn network_address(&self) -> Option<SocketAddr> {
        self.authority.as_ref().and_then(|authority| authority.network)
    }

    /// Gateway `id`'s machine credential, which management derives the same way, and which always authenticates it as
    /// that gateway.
    /// # Errors
    /// Reports a stopped control, and rejects an ID that isn't 1 to 128 visible ASCII characters without `/`.
    pub fn gateway_credential(&self, id: &str) -> io::Result<String> {
        let issuer = self.issuer.as_ref().ok_or_else(|| io::Error::other("control is not running"))?;
        if id.is_empty() || id.len() > 128 || !id.bytes().all(|byte| byte.is_ascii_graphic() && byte != b'/') {
            return Err(io::Error::other("invalid gateway ID"));
        }
        Ok(issuer.machine(chunk_control::MachineKind::Gateway, id))
    }

    /// The route a local gateway sends every player on: to core's endpoint, with its credential.
    /// # Errors
    /// Reports a stopped control.
    pub fn route(&self) -> io::Result<Route> {
        let gateway = self.gateway.clone().ok_or_else(|| io::Error::other("core has no gateway"))?;
        Ok(Route {
            environment: self.environment.clone(),
            core: Some(self.control_connection()?.endpoint.clone()),
            gateway,
            machines: MachineAddresses::Private,
            limits: None,
            sleeping: chunk_proxy::Sleeping::default(),
        })
    }

    /// Replaces the secrets of actions that start from now on.
    pub fn set_secrets(&self, secrets: chunk_backend::Secrets) {
        if let Some(backend) = &self.handle {
            backend.set_secrets(secrets);
        }
    }

    /// Makes `bundle` resident beside earlier versions, retrying while the backend is busy, and waits until it is
    /// ready: until the work it waits on, such as building its indexes, is done.
    /// # Errors
    /// Reports a stopped, busy or rejecting backend, and work that failed.
    pub async fn deploy(&self, bundle: chunk_contract::Deployment) -> io::Result<()> {
        let backend = self.handle.as_ref().ok_or_else(|| io::Error::other("backend is not running"))?;
        for _ in 0..50 {
            match backend.deploy(bundle.clone()).await {
                Err(chunk_backend::Error::Busy) => tokio::time::sleep(Duration::from_millis(200)).await,
                result => return result.map_err(io::Error::other),
            }
        }
        Err(io::Error::other("backend stayed busy for 10s; deployment not activated"))
    }

    /// Makes `bundle` resident beside earlier versions as [`Self::deploy`] does, but keeps waiting while the backend is
    /// busy, such as while it holds as many versions as it can, until `cancel` or five minutes have passed. Returns whether
    /// it deployed.
    /// # Errors
    /// Reports a stopped or rejecting backend, and a backend that stayed busy.
    pub async fn deploy_when_free(
        &self,
        bundle: chunk_contract::Deployment,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> io::Result<bool> {
        let backend = self.handle.as_ref().ok_or_else(|| io::Error::other("backend is not running"))?;
        let waiting = tokio::time::Instant::now();
        loop {
            match backend.deploy(bundle.clone()).await {
                Err(chunk_backend::Error::Busy) => {
                    if waiting.elapsed() >= SLOT_WAIT {
                        return Err(io::Error::other(format!(
                            "the backend held {} deployments and none retired within {} minutes to make room",
                            chunk_backend::MAX_DEPLOYMENTS,
                            SLOT_WAIT.as_secs() / 60
                        )));
                    }
                    tokio::select! {
                        () = cancel.cancelled() => return Ok(false),
                        () = tokio::time::sleep(Duration::from_millis(200)) => {}
                    }
                }
                result => return result.map(|()| true).map_err(io::Error::other),
            }
        }
    }

    /// Makes `release` control's current release. Local JVMs launch from its release directory under `releases/` in the
    /// state directory. Earlier releases start draining under `drain` and keep their sessions.
    /// # Errors
    /// Reports a stopped control or a rejected release.
    pub fn activate(&self, release: chunk_control::Release, drain: chunk_control::DrainPolicy) -> io::Result<()> {
        self.activate_stopping(release, drain, &BTreeSet::new())
    }

    /// Like [`Self::activate`], and in the same commit asks `stop` to stop at once rather than drain.
    /// # Errors
    /// Reports a stopped control or a rejected release.
    pub fn activate_stopping(
        &self,
        release: chunk_control::Release,
        drain: chunk_control::DrainPolicy,
        stop: &BTreeSet<String>,
    ) -> io::Result<()> {
        self.control()?.activate_release_stopping(release, drain, stop).map_err(io::Error::other)
    }

    /// Whether the backend stopped.
    #[must_use]
    pub fn failed(&self) -> bool {
        self.backend.as_ref().is_some_and(|backend| backend.task.is_finished())
    }

    #[must_use]
    pub fn control_failed(&self) -> bool {
        self.control.as_ref().is_some_and(|control| control.task.is_finished())
    }

    /// Stops the machine of every host a launcher started, retrying until each stop is confirmed or `bound` passed, and
    /// returns whether all were. Control admits nothing afterwards.
    pub(crate) async fn stop_machines(&self, bound: Duration) -> bool {
        let (Some(runner), Ok(control)) = (&self.runner, self.control()) else { return true };
        self.end_recordings();
        let stopping = async {
            // Control stops the hosts it knows, and the runner the machines only launch records name.
            while let Err(error) = control.shutdown().await.and(runner.shutdown().await) {
                tracing::warn!(%error, "machine stop unconfirmed; retrying");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        };
        tokio::time::timeout(bound, stopping).await.is_ok()
    }

    /// Ends every AOT cache recording, so no release while core stops waits for an upload.
    fn end_recordings(&self) {
        if let Some(aot) = &self.aot {
            aot.close();
        }
    }

    /// Stops every JVM, then control, retrying until each JVM has confirmed its exit, however long that takes. The
    /// host and backend stay until then. `on_wait` runs once, when a first attempt fails.
    /// # Errors
    /// Reports control shutdown errors.
    pub async fn stop_control(&mut self, on_wait: impl Fn()) -> io::Result<()> {
        let mut waiting = false;
        self.recovery = None;
        // Awaited so its handles on the backend and control are gone before either stops.
        if let Some(crons) = self.crons.take() {
            crons.abort();
            let _ = crons.await;
        }
        self.end_recordings();
        // Kept until remote machines have stopped, since only control's launch records name some of them.
        let control = self.control().ok();
        if let Some(control) = &control {
            // While control serves, a JVM that outlived an earlier control can still re-attach and be stopped.
            while let Err(error) = control.shutdown().await
                && !self.control_failed()
            {
                wait_for_jvms(&on_wait, &mut waiting, &error).await;
            }
        }
        self.authority = None;
        let mut result = Ok(());
        if let Some(control) = self.control.take()
            && let Err(error) = control.stop().await
        {
            tracing::error!(%error, "control shutdown failed");
            result = Err(error);
        }
        if let Some(host) = &self.host {
            while let Err(error) = host.shutdown().await {
                wait_for_jvms(&on_wait, &mut waiting, &error).await;
            }
        }
        self.host = None;
        // Stops the remote machines control could not, as once its store stopped.
        if let Some(runner) = &self.runner {
            while let Err(error) = runner.shutdown().await {
                wait_for_jvms(&on_wait, &mut waiting, &error).await;
            }
        }
        drop(control);
        result
    }

    /// Stops core as [`Self::stop`] does, but leaves the machines its launcher started running, for the next core on
    /// this state directory to adopt.
    /// # Errors
    /// Reports the last control or backend shutdown error.
    pub(crate) async fn hand_over(mut self) -> io::Result<()> {
        if let Ok(control) = self.control() {
            control.hand_over();
        }
        (self.recovery, self.runner) = (None, None);
        let started = std::time::Instant::now();
        let stopped = self.stop(|| {}).await;
        tracing::info!(elapsed = ?started.elapsed(), "core stopped, leaving its JVMs to the next one");
        stopped
    }

    /// Stops control as [`Self::stop_control`] does, then the backend.
    /// # Errors
    /// Reports the last control or backend shutdown error.
    pub async fn stop(mut self, on_wait: impl Fn()) -> io::Result<()> {
        let mut result = self.stop_control(on_wait).await;
        // The service joins the backend engine only once this last outside handle is gone.
        if let Some(handle) = self.handle.take() {
            tokio::task::spawn_blocking(move || drop(handle)).await.map_err(io::Error::other)?;
        }
        if let Some(backend) = self.backend.take()
            && let Err(error) = backend.stop().await
        {
            result = Err(error);
        }
        result
    }
}

/// Hands the backend each release control makes current, whose crons it then runs. Ends when control stops.
async fn follow_crons(control: Arc<chunk_control::Control>, backend: chunk_backend::Backend) {
    let mut commits = control.subscribe();
    let mut scheduled = None;
    loop {
        let Ok(current) = control.current_release() else { return };
        if let Some(release) = current.filter(|release| scheduled.as_ref() != Some(release)) {
            let result = match chunk_backend::DeploymentId::new(&release) {
                Ok(id) => backend.schedule_crons(Some(id)).await,
                Err(error) => Err(error.into()),
            };
            match result {
                Ok(()) => scheduled = Some(release),
                Err(error) => {
                    if !matches!(error, chunk_backend::Error::Busy | chunk_backend::Error::Overloaded(_)) {
                        tracing::warn!(%error, release, "crons not scheduled; retrying");
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
        }
        if commits.changed().await.is_err() {
            return;
        }
    }
}

/// Where control recovers JVMs launched with `endpoints`: the endpoint they share, taking `previous` for launch records
/// that name none, or `None` when no endpoint is known. A control launches JVMs only after every earlier one has
/// exited, so they share at most one.
fn survivor_bind(endpoints: &BTreeSet<Option<String>>, previous: Option<&str>) -> io::Result<Option<SocketAddr>> {
    let known: BTreeSet<_> = endpoints.iter().filter_map(|endpoint| endpoint.as_deref().or(previous)).collect();
    let mut known = known.into_iter();
    match (known.next(), known.next()) {
        (None, _) => Ok(None),
        (Some(endpoint), None) => address(endpoint)
            .map(Some)
            .ok_or_else(|| io::Error::other(format!("surviving JVM has invalid control endpoint {endpoint}"))),
        (Some(_), Some(_)) => Err(io::Error::other("surviving JVMs were given different control endpoints")),
    }
}

/// Where runners on other machines reach core: its network listener, at the private address when it binds an
/// unspecified one, and otherwise control's endpoint.
fn runner_endpoint(ready: &chunk_control::server::Ready, private: Option<IpAddr>) -> String {
    match (ready.network, private) {
        (Some(network), _) if !network.ip().is_unspecified() => format!("http://{network}"),
        (Some(network), Some(private)) => format!("http://{}", SocketAddr::new(private, network.port())),
        _ => ready.connection.endpoint.clone(),
    }
}

fn address(endpoint: &str) -> Option<SocketAddr> {
    endpoint.strip_prefix("http://")?.parse().ok()
}

fn host_config(config: &CoreConfig) -> chunk_control::ProcessHostConfig {
    chunk_control::ProcessHostConfig {
        directory: config.state.join("control").join("nodes"),
        releases: config.state.join("releases"),
        assets: config.assets.clone(),
        java: config.java.clone(),
        environment: config.environment.clone(),
        environment_name: config.environment_name.clone(),
        private_address: config.private_address,
    }
}

/// The local gateway's ID, recorded in `state` on first start so that the claims it holds outlive a restart.
fn gateway_id(state: &Path) -> io::Result<String> {
    let path = state.join("gateway-id");
    match fs::read_to_string(&path) {
        Ok(id) => Ok(id),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let id = uuid::Uuid::new_v4().to_string();
            fs::create_dir_all(state)?;
            let written = path.with_extension("tmp");
            // Synced before the rename, so a crash can't leave an empty ID.
            let mut file = fs::File::create(&written)?;
            file.write_all(id.as_bytes())?;
            file.sync_all()?;
            fs::rename(written, path)?;
            fs::File::open(state)?.sync_all()?;
            Ok(id)
        }
        Err(error) => Err(error),
    }
}

fn if_present(removed: io::Result<()>) -> io::Result<()> {
    match removed {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Waits before the next attempt to stop the JVMs, calling `on_wait` the first time.
async fn wait_for_jvms(on_wait: &impl Fn(), waiting: &mut bool, error: &chunk_control::Error) {
    if !std::mem::replace(waiting, true) {
        tracing::warn!(%error, "JVM exit unconfirmed; retrying until every JVM stops");
        on_wait();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
}
