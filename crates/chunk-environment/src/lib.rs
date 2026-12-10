//! The environment process: core, which serves its bundle or, under management, what management deploys.

mod core;
mod limits;
mod logs;
mod managed;

#[cfg(unix)]
pub use self::core::CommandLauncher;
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

const STARTUP: Duration = Duration::from_secs(30);
/// How long a stopped managed core spends shipping its last log lines and usage.
const FINAL_SHIPMENT: Duration = Duration::from_secs(5);

pub struct Config {
    pub core: Box<CoreConfig>,
    /// Set when the management service deploys the environment; otherwise core serves its bundle.
    pub management: Option<ManagementConfig>,
}

impl Config {
    /// Reads `CHUNK_ENVIRONMENT_ID` (or `CHUNK_ENVIRONMENT`), `CHUNK_STATE`, `CHUNK_CONTROL_BIND`, `CHUNK_CORE_BIND`,
    /// `CHUNK_PRIVATE_ADDRESS`, the `CHUNK_REPLICATION_*` variables, `CHUNK_FUNCTION_RUNNER` with
    /// `CHUNK_FUNCTION_RUNNER_CREDENTIAL` to run backend functions on a function runner, and the [`CoreLimits`]
    /// variables, which default to [`CoreLimits::MANAGED`] under management. With `CHUNK_MANAGEMENT_URL`, it also reads
    /// `CHUNK_ENVIRONMENT_TOKEN` and `CHUNK_SUSPEND_AFTER_SECONDS` and serves what management deploys, replicating the
    /// log where management says when it grants object storage; otherwise it serves `CHUNK_BUNDLE`. Control's
    /// connection record goes to `$CHUNK_STATE/control.json`.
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
        let management = match optional("CHUNK_MANAGEMENT_URL")? {
            Some(url) => {
                let suspend_after = optional("CHUNK_SUSPEND_AFTER_SECONDS")?.map(Duration::from_secs);
                if suspend_after.is_some_and(|after| after.is_zero()) {
                    return Err(io::Error::other("CHUNK_SUSPEND_AFTER_SECONDS must be at least 1"));
                }
                Some(ManagementConfig { url, token: required("CHUNK_ENVIRONMENT_TOKEN")?, suspend_after })
            }
            None => None,
        };
        let core = CoreConfig {
            bundle: if management.is_some() { None } else { Some(required("CHUNK_BUNDLE")?) },
            environment,
            // Under management, the first desired state names the environment and grants its secrets.
            environment_name: None,
            secrets: chunk_backend::Secrets::default(),
            control_record: state.join("control.json"),
            assets: state.join("assets"),
            state,
            control_bind: optional("CHUNK_CONTROL_BIND")?.unwrap_or(([127, 0, 0, 1], 25567).into()),
            core_bind: optional("CHUNK_CORE_BIND")?,
            private_address: optional("CHUNK_PRIVATE_ADDRESS")?,
            java: "java".into(),
            environment_token: management.as_ref().map(|management| management.token.clone()),
            fresh: false,
            defers_retirement: management.is_some(),
            replication: chunk_store::Replication::from_env().map_err(io::Error::other)?,
            fork: None,
            executor: function_runner()?,
            limits: CoreLimits::from_env(if management.is_some() {
                CoreLimits::MANAGED
            } else {
                CoreLimits::default()
            })?,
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

/// Runs core until `stop` or until one of its services stops. Under management, core opens its log once management
/// first answers, JVMs run on machines management provides, and a core that management fences stops.
/// # Errors
/// Reports startup errors, a service that stopped on its own, a fenced core, and shutdown errors, including a replicated
/// log whose final flush failed. A managed core stopped before management answered reports that too.
pub async fn run(config: Config, stop: CancellationToken) -> io::Result<()> {
    run_core(*config.core, config.management, stop, RELEASE_TIMEOUT).await
}

/// With management, machine stops still unconfirmed `release_bound` into shutdown are left to management.
async fn run_core(
    config: CoreConfig,
    management: Option<ManagementConfig>,
    stop: CancellationToken,
    release_bound: Duration,
) -> io::Result<()> {
    let mut config = config;
    let state = config.state.clone();
    let management = match management {
        Some(management) => {
            logs::LINES.capture();
            if config.private_address.is_none() {
                config.private_address = Some(managed::private_address(&management.url).await?);
            }
            let Some(registration) = managed::Registration::attach(&management, &mut config, &stop).await? else {
                return Err(io::Error::other("stopped before management answered; the log was never opened"));
            };
            let lease = watch::Sender::new(managed::Lease::Waiting);
            let launcher = Arc::new(managed::ManagementLauncher::new(management.client(), lease.subscribe()));
            Some((management, lease, launcher, registration))
        }
        None => None,
    };
    let launcher = management.as_ref().map(|(_, _, launcher, ..)| launcher.clone());
    let core = match &launcher {
        Some(launcher) => Core::start_with_launcher(config, RunnerConfig::new(launcher.clone())).await?,
        None => Core::start(config, || {}).await?,
    };
    let managed = management.map(|(management, lease, _, registration)| {
        managed::Managed::new(&management, lease, registration, &state, &core)
    });
    let stopping = managed.as_ref().map(managed::Managed::stopping).unwrap_or_default();
    let renewer = managed.as_ref().map(managed::Managed::renewer);
    let telemetry = managed.as_ref().map(managed::Managed::telemetry);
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
    let mut managed = Box::pin(async {
        match managed {
            Some(managed) => managed.run().await,
            None => std::future::pending().await,
        }
    });
    let mut attached = true;
    let failure = tokio::select! {
        () = stop.cancelled() => Ok(()),
        failure = failed => Err(io::Error::other(failure)),
        error = &mut managed => {
            attached = false;
            Err(error)
        }
    };
    // Machines stop while the attach keeps the lease their releases carry current, though it activates nothing more.
    // Management releases the machines of a core it superseded, so once `release_bound` passes the rest are left to it.
    if let Some(launcher) = &launcher {
        stopping.cancel();
        let machines = core.stop_machines(release_bound);
        tokio::pin!(machines);
        let stopped = loop {
            tokio::select! {
                stopped = &mut machines => break stopped,
                error = &mut managed, if attached => {
                    tracing::warn!(%error, "management attach ended during shutdown");
                    attached = false;
                }
            }
        };
        if !stopped {
            launcher.abandon();
        }
    }
    drop(managed);
    // The core attach ended with `managed`, so an attach that takes no lease renews the log store's credentials, and
    // telemetry counts awake time, through the final flush.
    let stopped = managed::renewing(renewer, core.stop(|| {}));
    let result = if let Some(telemetry) = &telemetry { telemetry.counting(stopped).await } else { stopped.await };
    if let Some(telemetry) = telemetry {
        telemetry.finish(FINAL_SHIPMENT).await;
    }
    failure.and(result)
}

/// A service task and the token that stops it.
struct Running {
    stop: CancellationToken,
    task: JoinHandle<io::Result<()>>,
}

impl Running {
    /// Waits for the service in `slot` to report readiness, emptying `slot` if it stops first.
    async fn ready<T>(slot: &mut Option<Self>, started: oneshot::Receiver<T>, name: &str) -> io::Result<T> {
        match tokio::time::timeout(STARTUP, started).await {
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
