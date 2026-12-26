//! Runs backend functions compiled to WebAssembly, one fresh instance per call.
//!
//! Guests implement the ABI in this crate's README. Host imports are async on
//! the Rust side and blocking for the guest: wasmtime parks the call's fiber
//! while a [`Host`] future is pending. Calls need a Tokio runtime with time
//! enabled.

mod abi;
mod call;
mod config;
mod error;
mod host;
mod runtime;
#[cfg(feature = "snapshot")]
mod snapshot;
mod wasi;

pub use config::Config;
pub use error::{CallError, Error};
pub use host::{Clock, Host, HostError, LogStream};
pub use runtime::{Module, Runtime};
#[cfg(feature = "snapshot")]
pub use snapshot::SnapshotError;
