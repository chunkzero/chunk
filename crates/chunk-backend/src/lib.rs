//! One environment engine thread owns speculative state and commits mutations, which mutation engines execute
//! against snapshots of it: it validates each execution's reads against the commits staged since its snapshot, and
//! stages it or runs it again. Read engines run queries and subscriptions. Durable storage runs on a commit thread;
//! replies and updates wait for its ordered acks.

/// Logs a line backend code wrote through `console` at its method's level, so filters and log capture see its severity.
macro_rules! console {
    ($level:expr, $($fields:tt)*) => {
        match $level {
            "error" => tracing::error!(target: "chunk_backend::console", $($fields)*),
            "warn" => tracing::warn!(target: "chunk_backend::console", $($fields)*),
            "debug" => tracing::debug!(target: "chunk_backend::console", $($fields)*),
            _ => tracing::info!(target: "chunk_backend::console", $($fields)*),
        }
    };
}

mod actions;
mod actor;
mod commands;
mod commit;
mod effects;
mod engine;
mod evaluate;
mod hooks;
mod http;
mod limits;
mod migrations;
mod moves;
mod reads;
mod send;
pub mod server;
mod service;
mod system;
mod timing;

pub use actions::{ActionHandle, ActionId, ActionIdentity, ActionStatus};
pub use actor::MAX_DEPLOYMENTS;
pub use commands::{
    CommandCatalog, CommandEffect, CommandEffects, CommandIdentity, CommandRequest, CommandScope,
    CommandSuggestionRequest,
};
pub use effects::{ActionEffects, Secrets};
pub use engine::{DeploymentId, ExecutionError, Executor, Json};
pub use http::{HttpRequest, HttpResponse, MAX_HTTP_BODY};
pub use limits::{ACTION_HEAP_BYTES, Budgets, Limit};
pub use moves::PlayerMoves;
pub use send::{SendBudget, SendCharge};
pub use service::{
    Backend, Call, GroupSubscription, GroupUpdate, Progress, Readiness, RequestCharge, Subscription, Update,
};
pub use system::{ScopeLock, System};
#[cfg(feature = "bench-support")]
pub use timing::{Phase, observe};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum Error {
    #[error("backend capacity reached")]
    Busy,
    #[error("backend overloaded: {0}")]
    Overloaded(Limit),
    #[error("commit rejected; retry the operation")]
    Retry,
    #[error("action outcome unknown; do not retry under a new invocation identity")]
    ActionOutcomeUnknown,
    #[error("backend stopped")]
    Closed,
    #[error("request cancelled")]
    Cancelled,
    #[error("invalid backend request: {0}")]
    Invalid(&'static str),
    #[error("function or document contract mismatch")]
    Contract,
    #[error("unknown or inaccessible function")]
    Unknown,
    #[error("deployment is not ready")]
    NotReady,
    #[error("deployment is retiring")]
    Retired,
    #[error("{0}")]
    Migration(String),
    #[error("operation ID was reused for a different request")]
    OperationMismatch,
    #[error("commit pipeline failed; recover the operation outcome after restarting the backend")]
    CommitFailed,
    #[error("{0}")]
    Execution(std::sync::Arc<ExecutionError>),
    #[error("storage: {0}")]
    Storage(std::sync::Arc<chunk_store::Error>),
    #[error("I/O: {0}")]
    Io(std::sync::Arc<std::io::Error>),
    #[error("JSON: {0}")]
    Json(std::sync::Arc<serde_json::Error>),
}

impl From<ExecutionError> for Error {
    fn from(error: ExecutionError) -> Self {
        Self::Execution(error.into())
    }
}
impl From<chunk_store::Error> for Error {
    fn from(error: chunk_store::Error) -> Self {
        match error {
            chunk_store::Error::JobBudget => Limit::Jobs.exceeded(),
            chunk_store::Error::Migration(message) => Self::Migration(message),
            error => Self::Storage(error.into()),
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.into())
    }
}
impl From<serde_json::Error> for Error {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error.into())
    }
}

impl Error {
    /// A commit the store refused for its own size, or for a full job queue or store, which retrying won't change.
    pub(crate) fn is_capacity(&self) -> bool {
        matches!(self, Self::Overloaded(Limit::Jobs))
            || matches!(self, Self::Storage(error) if matches!(error.as_ref(), chunk_store::Error::Capacity))
    }

    pub(crate) fn is_rejected_commit(&self) -> bool {
        matches!(self, Self::Overloaded(Limit::Jobs) | Self::Migration(_))
            || matches!(self, Self::Storage(error) if matches!(error.as_ref(), chunk_store::Error::Conflict { .. } | chunk_store::Error::Invalid(_) | chunk_store::Error::Capacity | chunk_store::Error::OperationMismatch | chunk_store::Error::RolledBack(_)))
    }
}

#[cfg(test)]
mod tests;
