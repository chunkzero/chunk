//! Durable local placement and player ownership, independent of gameplay data.

mod admission;
mod assets;
mod caches;
mod callers;
mod capacity;
mod delivery;
mod displacement;
mod drain;
mod draining;
pub mod gateway;
mod held;
mod host;
mod idle;
pub mod jvm;
mod launches;
mod machines;
mod moves;
mod nodes;
mod operations;
pub mod operator;
mod placement;
mod pools;
mod process;
mod reconcile;
mod recovery;
mod releases;
mod roster;
pub mod seats;
pub mod server;
mod session_methods;
mod sessions;
mod state;
mod sync;
pub use assets::DeploymentAssets;
pub use callers::{ArrivedClaim, Reservation, SessionScope, StoredClaim};
pub use draining::{DESTINATION_HOLD, DrainPolicy, RECONNECT_GRACE};
pub use nodes::NodeStatus;
pub use session_methods::{CapturedSession, MethodOutcome, PreparedSessionMethod};

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use chunk_proto::control::v1::DeploymentRef;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex as AsyncMutex;

pub use host::{
    Host, HostLaunch, JvmIdentity, MachineProfile, ProcessHostConfig, Progress, Registration, RuntimeConnection,
    StartupCache,
};
pub use launches::{Launch, recorded_launches};
pub use machines::MachineKind;
pub use moves::{MoveRequest, MoveSource};
pub use operations::Operations;
pub use process::ProcessHost;
pub use roster::{RosterMember, RosterMove};
pub use seats::{SeatRequest, Seating, Ticket};
pub use state::Generation;
use state::{Authority, State};

pub use chunk_contract::ControlConnection;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionType {
    pub app: String,
    pub machine_profile: String,
    pub capacity: u32,
}

pub const DEFAULT_IDLE_NODE_TIMEOUT_SECONDS: u32 = 60;
/// The highest `max_processes` a release may declare.
pub const MAX_PROCESSES: u16 = 256;

/// Control's reply to a claim, roster or seating once it is shutting down. Nothing was admitted, and the control that
/// opens its state next may admit it.
pub const DRAINING: &str = "control draining";

/// Control's reply to a login routed with a release that no longer accepts logins. Nothing was reserved, so the proxy
/// routes the login again through the current release.
pub const ROUTE_AGAIN: &str = "routed release no longer accepts logins";

/// Control's reply to a login or seating whose player holds a seat, and to a seating whose player already owns a claim.
pub const ALREADY_OWNED: &str = "player already owned";

/// Control's reply to a login whose player older gateway claims still own. Control withdraws them, and the login is
/// retried under the same operation ID until they're released.
pub const DISPLACING: &str = "displacing the player's older login";

/// Control's reply to an activation while other members of its roster have yet to activate. Nothing was admitted.
pub const ROSTER_WAITING: &str = "roster awaiting members";

/// Control's reply to claiming or activating a claim whose session retired before admitting its player. Nothing was
/// admitted, and the claim only ends.
pub const DESTINATION_RETIRED: &str = "destination session retired";

/// Control's reply to an operation ID first used for a different claim request.
pub const OPERATION_CHANGED: &str = "claim operation changed";

/// Control's reply to a drain's operation ID first used for another drain.
pub const DRAIN_CHANGED: &str = "drain changed";

/// Control's reply to a move's operation ID first used for another move.
pub const MOVE_CHANGED: &str = "move operation changed";

/// Control's reply to a move whose operation ID already names a claim.
pub const MOVE_NAMES_CLAIM: &str = "move operation already names a claim";

/// Control's reply to an operator's operation ID first used for another method or other arguments.
pub const OPERATOR_CALL_CHANGED: &str = "operator operation first used for another call";

/// Control's reply to a JVM's move of a player whose claim another host serves.
pub const NOT_HOSTED: &str = "the player's claim is not on this host";

/// Control's reply to a move of a seated player, whom no gateway holds to carry the move out.
pub const SEATED: &str = "a seated player can't move";

/// The environment one control authority serves.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub environment: String,
    /// Whether the caller, instead of control, retires drained releases through [`Control::due_releases`]. Control then
    /// only moves arrived players away from releases past their maximum age. Not part of the durable configuration.
    #[serde(skip)]
    pub defers_retirement: bool,
}

/// One deployment version's apps, profiles and limits. Control runs every release that still has hosts, and new
/// logins route through the current one.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub apps: BTreeMap<String, chunk_contract::AppArtifact>,
    pub deployment: DeploymentRef,
    /// The ID of the release the deployment runs, which names the archive runners download and the directory local
    /// JVMs launch from.
    pub release_id: String,
    pub profiles: BTreeMap<String, MachineProfile>,
    pub session_types: BTreeMap<String, SessionType>,
    /// Hosts this release may have launched at once; a host retired while holding players doesn't count until its
    /// process exits.
    pub max_processes: u16,
    /// Seconds a node may run without unfinished sessions before it is stopped; zero keeps idle nodes.
    pub idle_node_timeout_seconds: u32,
    /// The asset revision the deployment pins; an empty one when absent.
    #[serde(default)]
    pub assets: DeploymentAssets,
    #[serde(flatten)]
    pub contracts: Contracts,
}

/// Optional manifests carried over from the deployment contract.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Contracts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_methods: Option<chunk_contract::SessionMethods>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_configurations: Option<chunk_contract::SessionConfigurations>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destinations: Option<chunk_contract::DestinationManifest>,
}

impl Config {
    fn validate(&self) -> Result<()> {
        if self.environment.is_empty() || self.environment.len() > 100 {
            return Err(Error::Invalid("invalid control environment"));
        }
        Ok(())
    }
}

impl Release {
    fn validate(&self) -> Result<()> {
        if self.deployment.environment.is_empty()
            || self.deployment.deployment.is_empty()
            || !plain(&self.release_id)
            || self.max_processes == 0
            || self.max_processes > MAX_PROCESSES
            || self.idle_node_timeout_seconds > 3600
            || self.session_types.is_empty()
            || self
                .profiles
                .values()
                .any(|p| !(128..=8192).contains(&p.memory_mib) || !(1..=16).contains(&p.max_sessions))
            || self.session_types.values().any(|s| {
                !self.apps.contains_key(&s.app)
                    || !(1..=128).contains(&s.capacity)
                    || !self.profiles.contains_key(&s.machine_profile)
            })
        {
            return Err(Error::Invalid("invalid release configuration"));
        }
        let mut expected = BTreeMap::new();
        for (id, app) in &self.apps {
            app.validate().map_err(|_| Error::Invalid("invalid app manifest"))?;
            if *id != app.id {
                return Err(Error::Invalid("app identity mismatch"));
            }
            for (session, spec) in &app.sessions {
                expected.insert(
                    format!("{id}/{session}"),
                    SessionType {
                        app: id.clone(),
                        machine_profile: spec.machine_profile.clone(),
                        capacity: spec.capacity,
                    },
                );
            }
        }
        self.assets.validate()?;
        let contracts = &self.contracts;
        if let Some(destinations) = &contracts.destinations {
            destinations.validate_apps(&self.apps).map_err(Error::Invalid)?;
            destinations.validate_configurations(contracts.session_configurations.as_ref()).map_err(Error::Invalid)?;
            if destinations
                .entries
                .values()
                .any(|policy| !self.profiles.contains_key(&policy.destination.machine_profile))
            {
                return Err(Error::Invalid("destination references unknown machine profile"));
            }
        }
        if let Some(configurations) = &contracts.session_configurations {
            configurations.validate_apps(&self.apps).map_err(Error::Invalid)?;
        }
        if self.session_types != expected {
            return Err(Error::Invalid("session catalog differs from app manifests"));
        }
        if let Some(methods) = &contracts.session_methods {
            methods.validate().map_err(Error::Invalid)?;
            if serde_json::to_vec(methods)?.len() > 2 * 1024 * 1024
                || methods.methods.iter().any(|method| {
                    self.session_types
                        .get(&format!("{}/{}", method.app, method.session))
                        .is_none_or(|session| session.app != method.app)
                })
            {
                return Err(Error::Invalid("session method catalog differs from app manifests"));
            }
        }
        Ok(())
    }
}

pub struct Control {
    config: Config,
    host: Arc<dyn Host>,
    authority: Authority,
    operations: Mutex<BTreeMap<String, Arc<AsyncMutex<()>>>>,
    draining: std::sync::atomic::AtomicBool,
    /// Whether its hosts outlive it.
    handing_over: std::sync::atomic::AtomicBool,
    observations: Mutex<BTreeMap<String, nodes::Observation>>,
    /// Counts health passes, so `nodes` streams see health that isn't in the log.
    observed: tokio::sync::watch::Sender<u64>,
    recovery: recovery::Recovery,
    links: sync::Links,
    jvms: jvm::Jvms,
    /// Wakes the capacity executor.
    capacity: tokio::sync::Notify,
    /// Login claims reserved since control opened.
    logins: std::sync::atomic::AtomicU64,
    /// Recent launch failures of each warm pool.
    backoff: pools::Backoff,
    startup_caches: caches::StartupCaches,
}

impl Control {
    /// Opens the environment's one durable authority over control's system tables, first dropping every row when
    /// `fresh`. Runtime processes and their sockets are owned separately.
    /// # Errors
    /// Rejects changed configuration, corrupt state, another authority, or a stopped environment store.
    pub(crate) fn open(
        system: chunk_backend::System,
        config: Config,
        host: Arc<dyn Host>,
        fresh: bool,
    ) -> Result<Arc<Self>> {
        config.validate()?;
        let authority = Authority::open(system, &config, fresh)?;
        // A restore can lose a host's row while the JVM launched for it still runs.
        let mut surviving: BTreeSet<_> = authority.read()?.hosts.keys().cloned().collect();
        surviving.extend(host.unowned()?);
        surviving.retain(|id| !host.stopped(id));
        Ok(Arc::new(Self {
            recovery: recovery::Recovery::new(surviving),
            config,
            host,
            observations: Mutex::default(),
            observed: tokio::sync::watch::Sender::new(0),
            links: sync::Links::default(),
            jvms: jvm::Jvms::default(),
            authority,
            operations: Mutex::default(),
            draining: std::sync::atomic::AtomicBool::new(false),
            handing_over: std::sync::atomic::AtomicBool::new(false),
            capacity: tokio::sync::Notify::new(),
            logins: std::sync::atomic::AtomicU64::new(0),
            backoff: pools::Backoff::default(),
            startup_caches: caches::StartupCaches::default(),
        }))
    }

    fn state(&self) -> Result<Arc<State>> {
        self.authority.read()
    }

    fn update<T>(&self, change: impl FnOnce(&mut State) -> Result<T>) -> Result<T> {
        self.authority.update(change)
    }

    /// The lock serializing work on one operation. At most 1024 operations are in flight; beyond that, new work
    /// is refused as busy rather than queued.
    fn operation(&self, id: &str) -> Result<Arc<AsyncMutex<()>>> {
        let mut operations = self.operations.lock().map_err(|_| Error::Unresolved("operation mutex poisoned"))?;
        if operations.len() >= 1024 && !operations.contains_key(id) {
            // Only the map holds an idle lock, so dropping it cannot split a caller from its waiters.
            operations.retain(|_, lock| Arc::strong_count(lock) > 1);
            if operations.len() >= 1024 {
                return Err(Error::Busy);
            }
        }
        Ok(operations.entry(id.into()).or_default().clone())
    }

    /// Whether the environment store stopped or failed, so control can no longer commit.
    #[must_use]
    pub fn store_stopped(&self) -> bool {
        self.authority.stopped()
    }

    /// The position of the latest commit, updated after each one is readable.
    #[must_use]
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<Generation> {
        self.authority.feed().subscribe()
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid control request: {0}")]
    Invalid(&'static str),
    #[error("move refused: {0:?}")]
    Refused(chunk_contract::MoveRefusal),
    #[error("ownership or provisioning remains unresolved: {0}")]
    Unresolved(&'static str),
    #[error("local control capacity reached")]
    Capacity,
    /// Too much work is in flight; retry later.
    #[error("control busy")]
    Busy,
    #[error("runtime and JVM have stopped")]
    Stopped,
    #[error("control store: {0}")]
    Store(chunk_store::Error),
    #[error("environment store: {0}")]
    Backend(chunk_backend::Error),
    #[error("local host I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("control state: {0}")]
    Json(#[from] serde_json::Error),
    #[error("control message: {0}")]
    Decode(#[from] prost::DecodeError),
}

impl From<chunk_store::Error> for Error {
    fn from(error: chunk_store::Error) -> Self {
        match error {
            chunk_store::Error::Capacity => Self::Capacity,
            error => Self::Store(error),
        }
    }
}

impl From<chunk_backend::Error> for Error {
    fn from(error: chunk_backend::Error) -> Self {
        match error {
            chunk_backend::Error::Storage(inner) if matches!(*inner, chunk_store::Error::Capacity) => Self::Capacity,
            error => Self::Backend(error),
        }
    }
}

#[cfg(test)]
mod tests;

/// Runs `work`, which blocks on storage or on other writers, without stalling the async runtime: on a multi-threaded
/// runtime, the worker first hands its other tasks to another thread.
fn blocking<T>(work: impl FnOnce() -> T) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(work)
        }
        _ => work(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Whether `id` names a release as a single path component: ASCII letters, digits and hyphens.
fn plain(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}
