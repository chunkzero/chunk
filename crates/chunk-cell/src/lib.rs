//! The cell agent. It follows `CellService.Attach` for the cores management assigns this machine, runs each as its own
//! `chunk-environment` process, in its own cgroup and under its slot's user where it can, and reports them through
//! `CellService.ReportCores`.

mod attach;
mod cgroup;
mod desired;
mod exec;
mod process;
mod slot;
mod supervisor;
mod usage;

pub use exec::exec;

use chunk_service::{optional, required};
use std::{io, net::IpAddr, path::PathBuf, time::Duration};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub struct Config {
    pub management_url: String,
    /// The cell's token, which only the agent holds.
    pub token: String,
    /// Holds `cores/<environment>`, each core's state directory, and the agent's own files.
    pub state: PathBuf,
    /// Where cores listen for their JVMs and gateways.
    pub private_address: IpAddr,
    /// The `chunk-environment` binary.
    pub core_program: PathBuf,
    /// This binary, which runs each core through [`exec`].
    pub exec_program: PathBuf,
    /// Try to limit cores with cgroups, falling back to polling their memory when that fails.
    pub cgroups: bool,
    /// Each core's tokio worker threads.
    pub core_workers: u32,
    pub timing: Timing,
}

/// How quickly the agent acts.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often the agent checks its cores and polls their usage.
    pub tick: Duration,
    /// How long a core has to exit once asked before it is killed.
    pub grace: Duration,
    /// How often the agent reports when nothing changes.
    pub report: Duration,
    /// The wait before restarting a core after its first failure, doubling with each one in a row up to `max_backoff`.
    pub backoff: Duration,
    pub max_backoff: Duration,
    /// How long a core must run before its failures stop counting towards its backoff.
    pub stable: Duration,
    /// How often a running core's directory is measured.
    pub disk: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            tick: Duration::from_secs(1),
            grace: Duration::from_secs(90),
            report: Duration::from_secs(10),
            backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
            stable: Duration::from_secs(60),
            disk: Duration::from_secs(30),
        }
    }
}

impl Config {
    /// Reads `CHUNK_MANAGEMENT_URL`, `CHUNK_CELL_TOKEN`, `CHUNK_CELL_STATE` (default `/cell`), `CHUNK_PRIVATE_ADDRESS`
    /// (by default the address the agent reaches management from), `CHUNK_CELL_CORE_PROGRAM` (default
    /// `chunk-environment` beside this binary), `CHUNK_CELL_CGROUPS` (default true) and `CHUNK_CELL_CORE_WORKERS`
    /// (default 2).
    /// # Errors
    /// Reports missing or invalid variables, or a private address that can't be found.
    pub fn from_env() -> io::Result<Self> {
        let management_url: String = required("CHUNK_MANAGEMENT_URL")?;
        let exec_program = std::env::current_exe()?;
        let private_address = match optional("CHUNK_PRIVATE_ADDRESS")? {
            Some(address) => address,
            None => attach::private_address(&management_url)?,
        };
        Ok(Self {
            token: required("CHUNK_CELL_TOKEN")?,
            state: optional("CHUNK_CELL_STATE")?.unwrap_or_else(|| "/cell".into()),
            private_address,
            core_program: optional("CHUNK_CELL_CORE_PROGRAM")?
                .unwrap_or_else(|| exec_program.with_file_name("chunk-environment")),
            exec_program,
            cgroups: optional("CHUNK_CELL_CGROUPS")?.unwrap_or(true),
            core_workers: optional("CHUNK_CELL_CORE_WORKERS")?.unwrap_or(2),
            management_url,
            timing: Timing::default(),
        })
    }
}

/// Runs the cell until `stop`, then waits for every core to exit. The cores leave their JVMs running for those the next
/// agent on this state starts, since a cell is only stopped to be replaced or once management moved its cores away.
/// # Errors
/// Reports a state directory the agent can't use.
pub async fn run(config: Config, stop: CancellationToken) -> io::Result<()> {
    let limits = if config.cgroups {
        cgroup::Cgroups::setup().map_err(|error| format!("cgroups unavailable: {error}"))
    } else {
        Err("cgroups turned off".to_owned())
    };
    if let Err(reason) = &limits {
        tracing::warn!(reason, "limiting cores by polling their memory");
    }
    let client = chunk_management::Client::new(&config.management_url)
        .with_token(&config.token)
        .with_timeout(Duration::from_secs(10));
    let instance_id = uuid::Uuid::new_v4().to_string();
    let (desired, following) = watch::channel(None);
    let supervisor = supervisor::Supervisor::new(config, limits)?;
    let attach = supervisor.attach_request(instance_id.clone());
    let reports = supervisor.reports();
    tokio::select! {
        never = attach::follow(&client, &attach, &desired) => match never {},
        never = attach::report(&client, instance_id, reports, supervisor.timing().report) => match never {},
        stopped = supervisor.run(following, stop) => stopped,
    }
}

/// Runs the real supervisor with a benchmark-owned desired set, without a management connection.
/// Uses RSS polling, like a cell without writable cgroups. Only available to measurement tools.
/// # Errors
/// Reports a state directory the agent cannot use.
#[cfg(feature = "bench-support")]
pub async fn run_local_for_bench(
    config: Config,
    desired: watch::Receiver<Option<chunk_management::v1::CellServiceAttachResponse>>,
    stop: CancellationToken,
) -> io::Result<()> {
    supervisor::Supervisor::new(config, Err("local benchmark: RSS polling".into()))?.run(desired, stop).await
}
