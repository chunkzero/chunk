//! Draining a gateway: it stops accepting connections, and each player leaves it for another gateway when they next move
//! between sessions. Whoever hasn't by the cutoff is told in chat beforehand, then handed off, a few at a time, until
//! none remain or the deadline passes.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, watch},
    time::{Instant, sleep, sleep_until},
};
use tokio_util::sync::CancellationToken;

/// How long apart players are handed off, which spreads their logins elsewhere at about 20 a second.
const PACE: Duration = Duration::from_millis(50);
/// When whatever is left closes, counted from when handing off everyone starts.
pub(super) const DEADLINE: Duration = Duration::from_secs(300);
/// How long before the cutoff players are told of it, and what they're told.
const NOTICES: [(Duration, &str); 2] = [
    (Duration::from_secs(300), "The proxy restarts in 5 minutes. You will be reconnected automatically."),
    (Duration::from_secs(30), "The proxy restarts in 30 seconds. You will be reconnected automatically."),
];

/// Starts this gateway's drain and tells whether it still takes connections.
#[derive(Clone, Default)]
pub struct Drain(Arc<State>);

#[derive(Default)]
struct State {
    started: CancellationToken,
    /// Every player is handed off without waiting for their next move.
    everyone: CancellationToken,
    next: AtomicU64,
    /// Each player's handoff signal, by registration.
    players: Mutex<BTreeMap<u64, CancellationToken>>,
    changed: Notify,
    /// The latest notice for players.
    notice: watch::Sender<&'static str>,
}

impl Drain {
    /// Starts draining: the gateway stops accepting connections, and each player is handed off to another gateway at
    /// their next move, or once the cutoff passes.
    pub fn start(&self) {
        self.0.started.cancel();
    }

    /// Hands every player off now, starting the drain if it hasn't.
    pub fn hand_off_now(&self) {
        self.start();
        self.0.everyone.cancel();
    }

    /// Whether the gateway accepts connections, as a readiness check reports.
    #[must_use]
    pub fn ready(&self) -> bool {
        !self.0.started.is_cancelled()
    }

    /// Resolves once draining starts.
    pub(crate) async fn started(&self) {
        self.0.started.cancelled().await;
    }

    /// Resolves once every player is being handed off.
    pub(super) async fn everyone(&self) {
        self.0.everyone.cancelled().await;
    }

    /// A player's place in the drain, until it drops.
    pub(super) fn register(&self) -> Handoff {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let signal = CancellationToken::new();
        self.players().insert(id, signal.clone());
        self.0.changed.notify_one();
        Handoff { drain: self.clone(), id, signal, notices: self.0.notice.subscribe() }
    }

    /// Once draining starts, gives players until `cutoff` after it to move, sending the [`NOTICES`]. Then, or once asked
    /// to hand everyone off, signals each registered player in turn, one every [`PACE`], newcomers included.
    pub(super) async fn run(&self, cutoff: Duration) -> ! {
        self.started().await;
        tokio::select! {
            () = self.everyone() => {}
            () = self.wait(cutoff) => self.hand_off_now(),
        }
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

    /// Waits until `cutoff` passes, sending each notice that fits in it.
    async fn wait(&self, cutoff: Duration) {
        let ends = Instant::now() + cutoff;
        for (before, notice) in NOTICES.into_iter().filter(|(before, _)| *before < cutoff) {
            sleep_until(ends - before).await;
            self.0.notice.send_replace(notice);
        }
        sleep_until(ends).await;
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
    notices: watch::Receiver<&'static str>,
}

impl Handoff {
    /// Whether the gateway is draining, so the player's next move hands them off.
    pub fn draining(&self) -> bool {
        !self.drain.ready()
    }

    /// Resolves once the drain hands this player off without waiting for a move.
    pub fn signaled(&self) -> impl Future<Output = ()> + use<> {
        self.signal.clone().cancelled_owned()
    }

    /// The next notice for this player.
    pub async fn notice(&mut self) -> &'static str {
        if self.notices.changed().await.is_err() {
            // The drain this holds keeps the sender.
            std::future::pending::<()>().await;
        }
        *self.notices.borrow_and_update()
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

    const HOUR: Duration = Duration::from_secs(3600);

    fn run(drain: &Drain, cutoff: Duration) -> tokio::task::JoinHandle<()> {
        let drain = drain.clone();
        tokio::spawn(async move { drain.run(cutoff).await })
    }

    #[tokio::test(start_paused = true)]
    async fn hands_players_off_in_turn_once_told_to() {
        let drain = Drain::default();
        let (first, second) = (drain.register(), drain.register());
        let pacing = run(&drain, HOUR);
        drain.start();
        sleep(PACE * 4).await;
        assert!(!first.signal.is_cancelled() && !drain.ready());
        drain.hand_off_now();
        first.signaled().await;
        assert!(!second.signal.is_cancelled());
        second.signaled().await;
        let late = drain.register();
        late.signaled().await;
        pacing.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn warns_players_before_it_hands_them_off_at_the_cutoff() {
        let drain = Drain::default();
        let mut player = drain.register();
        let (pacing, started) = (run(&drain, HOUR), Instant::now());
        drain.start();
        assert!(player.notice().await.contains("5 minutes"));
        assert_eq!(started.elapsed().as_secs(), 3300);
        assert!(player.notice().await.contains("30 seconds"));
        assert_eq!(started.elapsed().as_secs(), 3570);
        assert!(!player.signal.is_cancelled());
        player.signaled().await;
        assert_eq!(started.elapsed().as_secs(), 3600);
        pacing.abort();
    }
}
