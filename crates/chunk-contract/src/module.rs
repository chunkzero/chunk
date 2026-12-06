//! The limits a backend module runs under. A build's describe and every invocation share them, so a module that
//! initializes within them at build time initializes within them on every call.

use std::time::Duration;

/// The time a query or mutation may run, its module's top-level code included. A describe gets the same, so top-level
/// code that outlasts it fails the build.
pub const MODULE_EXECUTION: Duration = Duration::from_secs(1);

/// The heap a module may use.
pub const MODULE_HEAP_BYTES: usize = 32 << 20;
/// The linear memory a module may use: its heap and scriptc's shadow stack, which lives beside it.
pub const MODULE_MEMORY_BYTES: usize = MODULE_HEAP_BYTES + (16 << 20);
/// The longest message either way, including a describe's contract: a migration's row, which may be a maximum-size
/// document, with its envelope.
pub const MODULE_MESSAGE_BYTES: usize = 2 << 20;
