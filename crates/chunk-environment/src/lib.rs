//! The environment process: core, which serves what management deploys.

mod core;
mod limits;
mod logs;
mod managed;

pub use self::core::{
    Core, CoreConfig, LaunchSpec, Launcher, READINESS, RELEASE_TIMEOUT, ReleaseArchive, RunnerConfig,
};
pub use limits::CoreLimits;
pub use logs::logging;
pub use managed::ManagementConfig;

use chunk_service::{optional, required};
use std::{io, sync::Arc, time::Duration};
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// How long a service has to become ready, or to transfer more of the log it opens: restoring one takes as long as its
/// size and the object storage need.
const STARTUP: Duration = Duration::from_secs(30);
/// How long a stopped managed core spends shipping its last log lines and usage.
const FINAL_SHIPMENT: Duration = Duration::from_secs(5);
/// The same when the next core waits for this one to exit; at most the last second or so of lines is lost.
const HAND_OVER_SHIPMENT: Duration = Duration::from_millis(500);

pub struct Config {
    pub core: Box<CoreConfig>,
    /// The management service that deploys the environment.
    pub management: ManagementConfig,
}

impl Config {
    /// Reads `CHUNK_ENVIRONMENT_ID` (or `CHUNK_ENVIRONMENT`), `CHUNK_STATE`, `CHUNK_MANAGEMENT_URL`,
    /// `CHUNK_ENVIRONMENT_TOKEN`, `CHUNK_SUSPEND_AFTER_SECONDS`, `CHUNK_CONTROL_BIND`, `CHUNK_CORE_BIND`,
    /// `CHUNK_PRIVATE_ADDRESS`, the `CHUNK_REPLICATION_*` variables, `CHUNK_FUNCTION_RUNNER` with
    /// `CHUNK_FUNCTION_RUNNER_CREDENTIAL` to run backend functions on a function runner, and the [`CoreLimits`]
    /// variables, which default to [`CoreLimits::MANAGED`]. Core serves what management deploys, replicating the log
    /// where management says when it grants object storage. Control's connection record goes to
    /// `$CHUNK_STATE/control.json`.
    /// # Errors
    /// Reports missing or invalid variables.
    pub fn from_env() -> io::Result<Self> {
        let environment = match optional("CHUNK_ENVIRONMENT_ID")? {
            Some(environment) => environment,
            None => {
                optional("CHUNK_ENVIRONMENT")?.ok_or_else(|| io::Error::other("CHUNK_ENVIRONMENT_ID is required"))?
            }
        };
        let state: std::path::PathBuf = required("CHUNK_STATE")?;
        let suspend_after = optional("CHUNK_SUSPEND_AFTER_SECONDS")?.map(Duration::from_secs);
        if suspend_after.is_some_and(|after| after.is_zero()) {
            return Err(io::Error::other("CHUNK_SUSPEND_AFTER_SECONDS must be at least 1"));
        }
        let management = ManagementConfig {
            url: required("CHUNK_MANAGEMENT_URL")?,
            token: required("CHUNK_ENVIRONMENT_TOKEN")?,
            suspend_after,
        };
        let core = CoreConfig {
            bundle: None,
            environment,
            // The first desired state names the environment and grants its secrets.
            environment_name: None,
            secrets: chunk_backend::Secrets::default(),
            control_record: state.join("control.json"),
            assets: state.join("assets"),
            state,
            control_bind: optional("CHUNK_CONTROL_BIND")?.unwrap_or(([127, 0, 0, 1], 25567).into()),
            core_bind: optional("CHUNK_CORE_BIND")?,
            private_address: optional("CHUNK_PRIVATE_ADDRESS")?,
            java: "java".into(),
            environment_token: Some(management.token.clone()),
            fresh: false,
            defers_retirement: true,
            replication: chunk_store::Replication::from_env().map_err(io::Error::other)?,
            fork: None,
            executor: function_runner()?,
            limits: CoreLimits::from_env(CoreLimits::MANAGED)?,
        };
        Ok(Self { core: Box::new(core), management })
    }
}

/// Reads `CHUNK_FUNCTION_RUNNER`, the endpoint of the function runner backend functions run on, with the credential in
/// `CHUNK_FUNCTION_RUNNER_CREDENTIAL`. Unset, they run in process.
fn function_runner() -> io::Result<chunk_backend::Executor> {
    Ok(match optional("CHUNK_FUNCTION_RUNNER")? {
        Some(endpoint) => {
            chunk_backend::Executor::Remote { endpoint, credential: required("CHUNK_FUNCTION_RUNNER_CREDENTIAL")? }
        }
        None => chunk_backend::Executor::InProcess,
    })
}

/// Runs core until `stop` or until one of its services stops. Core opens its log once management first answers, JVMs run
/// on machines management provides, and a core that management fences stops.
///
/// Stopping releases those machines, unless `handed_over` was cancelled first: then they keep running, and the next
/// core on the same state directory adopts their JVMs.
/// # Errors
/// Reports startup errors, a service that stopped on its own, a fenced core, and shutdown errors, including a replicated
/// log whose final flush failed. A core stopped while it restores its log ends without one, as nothing was written yet.
/// A managed core stopped before management answered reports that too.
pub async fn run(config: Config, stop: CancellationToken, handed_over: CancellationToken) -> io::Result<()> {
    Box::pin(run_core(*config.core, config.management, (stop, handed_over), RELEASE_TIMEOUT)).await
}

/// Machine stops still unconfirmed `release_bound` into shutdown are left to management.
async fn run_core(
    config: CoreConfig,
    management: ManagementConfig,
    (stop, handed_over): (CancellationToken, CancellationToken),
    release_bound: Duration,
) -> io::Result<()> {
    let mut config = config;
    let state = config.state.clone();
    logs::LINES.capture();
    if config.private_address.is_none() {
        config.private_address = Some(managed::private_address(&management.url).await?);
    }
    let Some(registration) = managed::Registration::attach(&management, &mut config, &stop).await? else {
        return Err(io::Error::other("stopped before management answered; the log was never opened"));
    };
    let lease = watch::Sender::new(managed::Lease::Waiting);
    let launcher = Arc::new(managed::ManagementLauncher::new(management.client(), lease.subscribe()));
    let opening = config.replication.as_ref().map(chunk_store::Replication::opening).unwrap_or_default();
    let mut starting = Box::pin(Core::start_with_launcher(config, RunnerConfig::new(launcher.clone())));
    let core = tokio::select! {
        core = &mut starting => core?,
        () = stop.cancelled() => {
            opening.cancel();
            let core = starting.await;
            if core.is_err() && opening.interrupted() {
                tracing::info!("stopped while restoring the log; the next start restores it");
                return Ok(());
            }
            core?
        }
    };
    let managed = managed::Managed::new(&management, lease, registration, &state, &core);
    let stopping = managed.stopping();
    let renewer = managed.renewer();
    let telemetry = managed.telemetry();
    tracing::info!("environment ready");
    let failed = async {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        loop {
            tick.tick().await;
            if core.failed() {
                break "backend stopped";
            }
            if core.control_failed() {
                break "control stopped";
            }
        }
    };
    let mut managed = Box::pin(managed.run());
    let mut attached = true;
    let failure = tokio::select! {
        () = stop.cancelled() => Ok(()),
        failure = failed => Err(io::Error::other(failure)),
        error = &mut managed => {
            attached = false;
            Err(error)
        }
    };
    stopping.cancel();
    let hands_over = failure.is_ok() && handed_over.is_cancelled();
    // Machines stop while the attach keeps the lease their releases carry current, though it activates nothing more.
    // Once `release_bound` passes the rest are left to the next core, which releases each machine it records no launch
    // for.
    let stopped = hands_over || {
        let machines = core.stop_machines(release_bound);
        tokio::pin!(machines);
        loop {
            tokio::select! {
                stopped = &mut machines => break stopped,
                error = &mut managed, if attached => {
                    tracing::warn!(%error, "management attach ended during shutdown");
                    attached = false;
                }
            }
        }
    };
    if !stopped {
        launcher.abandon();
    }
    drop(managed);
    // The core attach ended with `managed`, so an attach that takes no lease renews the log store's credentials, and
    // telemetry counts awake time, through the final flush.
    let closing = async { if hands_over { core.hand_over().await } else { core.stop(|| {}).await } };
    let result = telemetry.counting(managed::renewing(renewer, closing)).await;
    telemetry.finish(if hands_over { HAND_OVER_SHIPMENT } else { FINAL_SHIPMENT }).await;
    failure.and(result)
}

/// Waits for `started` until `limit` passes in which `opening` transferred nothing.
async fn while_advancing<T>(
    limit: Duration,
    opening: &chunk_store::Opening,
    started: impl Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    tokio::pin!(started);
    loop {
        let steps = opening.steps();
        let waited = tokio::time::timeout(limit, &mut started).await;
        let reached = opening.steps();
        if waited.is_ok() || reached == steps {
            return waited;
        }
        tracing::info!(steps = reached, "still opening the log from object storage");
    }
}

/// A service task and the token that stops it.
struct Running {
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Running {
    /// Waits for the service in `slot` to report readiness, emptying `slot` if it stops first. Fails once `opening`
    /// made no progress for [`STARTUP`].
    async fn ready<T>(
        slot: &mut Option<Self>,
        started: oneshot::Receiver<T>,
        name: &str,
        opening: &chunk_store::Opening,
    ) -> io::Result<T> {
        match while_advancing(STARTUP, opening, started).await {
            Ok(Ok(ready)) => return Ok(ready),
            Ok(Err(_)) => {}
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{name} did not become ready within {}s", STARTUP.as_secs()),
                ));
            }
        }
        let result = (&mut slot.as_mut().expect("service started").task).await;
        slot.take();
        match result {
            Ok(Err(error)) => Err(error),
            Err(error) => Err(io::Error::other(error)),
            Ok(Ok(())) => Err(io::Error::other(format!("{name} stopped before readiness"))),
        }
    }

    async fn stop(self) -> io::Result<()> {
        self.stop.cancel();
        self.task.await.map_err(io::Error::other)?
    }
}

#[cfg(test)]
mod tests;
