use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::{Error, Result};

/// A replicated store's opening, which takes as long as its log takes to restore. Clones follow the same one.
#[derive(Clone, Default)]
pub struct Opening(Arc<State>);

#[derive(Default)]
struct State {
    steps: AtomicU64,
    cancelled: AtomicBool,
    interrupted: AtomicBool,
}

impl Opening {
    /// Counts the transfers with object storage so far. While it advances, the opening is not stuck.
    #[must_use]
    pub fn steps(&self) -> u64 {
        self.0.steps.load(Ordering::Relaxed)
    }

    /// Asks a restore under way to stop with [`Error::Interrupted`]. One that already replaced the database finishes.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }

    /// Whether [`Self::cancel`] stopped a restore, which left no database behind.
    #[must_use]
    pub fn interrupted(&self) -> bool {
        self.0.interrupted.load(Ordering::Relaxed)
    }

    pub(super) fn step(&self) {
        self.0.steps.fetch_add(1, Ordering::Relaxed);
    }

    /// Counts a step of a restore, unless it should stop.
    pub(super) fn restoring(&self) -> Result<()> {
        self.step();
        if self.0.cancelled.load(Ordering::Relaxed) {
            self.0.interrupted.store(true, Ordering::Relaxed);
            return Err(Error::Interrupted);
        }
        Ok(())
    }
}
