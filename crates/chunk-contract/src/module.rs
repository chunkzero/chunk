//! The limits a backend module runs under. A build's describe and every invocation share them, so a module that
//! initializes within them at build time initializes within them on every call.

use std::time::Duration;

/// The time a query or mutation may run, its module's top-level code included. A describe gets the same, so top-level
/// code that outlasts it fails the build.
pub const MODULE_EXECUTION: Duration = Duration::from_secs(1);
/// The longest any invocation may run: an action's limit, and the most a query or mutation's may be raised to.
pub const MAX_EXECUTION: Duration = Duration::from_secs(30);

/// The heap a module may use.
pub const MODULE_HEAP_BYTES: usize = 32 << 20;
/// The linear memory a module may use: its heap and scriptc's shadow stack, which lives beside it.
pub const MODULE_MEMORY_BYTES: usize = MODULE_HEAP_BYTES + (16 << 20);
/// The longest message either way, including a describe's contract: a migration's row, which may be a maximum-size
/// document, with its envelope.
pub const MODULE_MESSAGE_BYTES: usize = 2 << 20;

/// Why a module whose top-level code draws randomness fails. The runtime seeds once, on first use, so a seed drawn
/// then would serve every call alike.
pub const TOP_LEVEL_RANDOMNESS: &str = "Top-level code can't use randomness; use it inside a handler";

/// The next 64 bits of an invocation's `SplitMix64` stream, whose state starts at the invocation's seed.
pub fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut value = *state;
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}
