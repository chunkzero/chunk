//! Draining a gateway: refusing new logins and handing each player off to another gateway, a few at a time, until none
//! remain or the deadline passes.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{sync::Notify, time::sleep};
use tokio_util::sync::CancellationToken;

/// How long apart players are handed off, which spreads their logins elsewhere at about 20 a second.
const PACE: Duration = Duration::from_millis(50);
/// When whatever is left closes.
pub(super) const DEADLINE: Duration = Duration::from_secs(300);

/// Starts this gateway's drain and tells whether it still takes connections.
#[derive(Clone, Default)]
pub struct Drain(Arc<State>);

#[derive(Default)]
struct State {
    started: CancellationToken,
    next: AtomicU64,
    /// Each player's handoff signal, by registration.
    players: Mutex<BTreeMap<u64, CancellationToken>>,
    changed: Notify,
}

impl Drain {
    /// Starts draining: new logins are refused, and each player is handed off to another gateway.
    pub fn start(&self) {
        self.0.started.cancel();
    }

    /// Whether the gateway takes new logins, as a readiness check reports.
    #[must_use]
    pub fn ready(&self) -> bool {
        !self.0.started.is_cancelled()
    }

    /// Resolves once draining starts.
    pub(super) async fn started(&self) {
        self.0.started.cancelled().await;
    }

    /// A player's handoff signal, until the registration drops.
    pub(super) fn register(&self) -> Handoff {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let signal = CancellationToken::new();
        self.players().insert(id, signal.clone());
        self.0.changed.notify_one();
        Handoff { drain: self.clone(), id, signal }
    }

    /// Once draining starts, signals each registered player in turn, one every [`PACE`], newcomers included.
    pub(super) async fn hand_off(&self) -> ! {
        self.started().await;
        let mut signaled = 0;
        loop {
            let next = self.players().range(signaled..).next().map(|(id, signal)| (*id, signal.clone()));
            match next {
                Some((id, signal)) => {
                    signal.cancel();
                    signaled = id + 1;
                    sleep(PACE).await;
                }
                None => self.0.changed.notified().await,
            }
        }
    }

    fn players(&self) -> MutexGuard<'_, BTreeMap<u64, CancellationToken>> {
        self.0.players.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One player's place in a drain.
pub(super) struct Handoff {
    drain: Drain,
    id: u64,
    signal: CancellationToken,
}

impl Handoff {
    /// Resolves once the drain hands this player off.
    pub async fn signaled(&self) {
        self.signal.cancelled().await;
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        self.drain.players().remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn hands_players_off_in_turn_once_started() {
        let drain = Drain::default();
        let (first, second) = (drain.register(), drain.register());
        let pacing = tokio::spawn({
            let drain = drain.clone();
            async move { drain.hand_off().await }
        });
        sleep(PACE * 4).await;
        assert!(!first.signal.is_cancelled() && drain.ready());
        drain.start();
        first.signaled().await;
        assert!(!second.signal.is_cancelled() && !drain.ready());
        second.signaled().await;
        let late = drain.register();
        late.signaled().await;
        pacing.abort();
    }
}
