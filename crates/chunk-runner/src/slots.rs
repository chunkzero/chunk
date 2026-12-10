//! The runner's instance budgets. A live guest, running or parked on its core's reply, holds memory, so live guests are
//! bounded in all and per environment and class. Only a running guest holds a turn on the runner's CPUs: it gives the
//! turn up while parked, and waits for its next. A guest whose core replied waits ahead of the rest, and a running guest
//! gives its turn to it at its next epoch tick, until it has run a quantum since it last waited behind the others. Then
//! it waits behind them, and a busy guest does so after each quantum. So a guest that mostly waits on its core doesn't
//! queue behind busy ones for each call, and busy ones still share the CPUs.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use chunk_proto::runner::v1::Class;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

use crate::tenants::Tenant;

/// How long a guest runs before it waits behind the others for its next turn.
const QUANTUM: Duration = Duration::from_millis(50);

pub(crate) struct Slots {
    live: Arc<Semaphore>,
    /// The live slots actions may hold, half of them, so actions parked on slow effects leave the rest to queries and
    /// mutations.
    actions: Arc<Semaphore>,
    running: Arc<Turns>,
    capacity: usize,
}

/// What an admitted invocation holds until it ends.
pub(crate) struct Admitted {
    _permits: Vec<OwnedSemaphorePermit>,
    pub turn: Turn,
}

impl Slots {
    pub fn new(live: usize, running: usize) -> Self {
        Self {
            live: Arc::new(Semaphore::new(live)),
            actions: Arc::new(Semaphore::new((live / 2).max(1))),
            running: Arc::new(Turns::new(running)),
            capacity: live,
        }
    }

    /// How many guests are live now.
    pub fn live(&self) -> usize {
        self.capacity - self.live.available_permits()
    }

    /// Waits for a live slot of `tenant`'s `class`, then of the runner's, then for a turn to run.
    pub async fn admit(&self, tenant: &Tenant, class: Class) -> Admitted {
        let mut budgets = vec![tenant.slots(class)];
        if class == Class::Action {
            budgets.push(&self.actions);
        }
        budgets.push(&self.live);
        let mut permits = Vec::with_capacity(budgets.len());
        for budget in budgets {
            permits.push(acquire(budget).await);
        }
        Admitted { _permits: permits, turn: Turn::take(self.running.clone()).await }
    }
}

/// A guest's turn on the runner's CPUs, shared by its host and its invocation.
#[derive(Clone)]
pub(crate) struct Turn(Arc<TurnState>);

struct TurnState {
    turns: Arc<Turns>,
    held: Mutex<Held>,
}

struct Held {
    /// The running slot and when it was taken, while the guest holds one.
    slot: Option<(Running, Instant)>,
    /// How long the guest has run since it last waited behind the others.
    ran: Duration,
}

impl Turn {
    async fn take(turns: Arc<Turns>) -> Self {
        let slot = turns.acquire(false).await;
        let held = Held { slot: Some((slot, Instant::now())), ran: Duration::ZERO };
        Self(Arc::new(TurnState { turns, held: Mutex::new(held) }))
    }

    /// Gives the running slot up, while the guest is parked.
    pub fn park(&self) {
        let mut held = self.held();
        if let Some((_, since)) = held.slot.take() {
            held.ran += since.elapsed();
        }
    }

    /// Waits for a running slot: ahead of the rest unless the guest has run a quantum since it last waited behind them.
    pub async fn resume(&self) {
        let ahead = self.held().ran < QUANTUM;
        let slot = self.0.turns.acquire(ahead).await;
        let mut held = self.held();
        if !ahead {
            held.ran = Duration::ZERO;
        }
        held.slot = Some((slot, Instant::now()));
    }

    /// A wait for the guest's next turn, once it has run a quantum or a guest waits ahead of it.
    pub fn preempt(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        {
            let held = self.held();
            let (_, since) = held.slot.as_ref()?;
            if held.ran + since.elapsed() < QUANTUM && !self.0.turns.waiting_ahead() {
                return None;
            }
        }
        let turn = self.clone();
        Some(Box::pin(async move {
            turn.park();
            tokio::task::yield_now().await;
            turn.resume().await;
        }))
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.0.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The runner's running slots. A freed slot goes to the guests waiting ahead, then to the rest, each in arrival order.
struct Turns(Mutex<Queue>);

struct Queue {
    free: usize,
    ahead: VecDeque<oneshot::Sender<()>>,
    behind: VecDeque<oneshot::Sender<()>>,
}

impl Turns {
    fn new(slots: usize) -> Self {
        Self(Mutex::new(Queue { free: slots, ahead: VecDeque::new(), behind: VecDeque::new() }))
    }

    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn waiting_ahead(&self) -> bool {
        self.queue().ahead.iter().any(|waiter| !waiter.is_closed())
    }

    async fn acquire(self: &Arc<Self>, ahead: bool) -> Running {
        let receiver = {
            let mut queue = self.queue();
            if queue.free > 0 {
                queue.free -= 1;
                return Running(self.clone());
            }
            let (sender, receiver) = oneshot::channel();
            if ahead { &mut queue.ahead } else { &mut queue.behind }.push_back(sender);
            receiver
        };
        let mut waiting = Waiting { turns: self.clone(), receiver };
        (&mut waiting.receiver).await.expect("a waiter's slot is handed over, never dropped");
        Running(self.clone())
    }

    /// Hands a freed slot to the first waiter still waiting, or keeps it.
    fn release(&self) {
        let mut queue = self.queue();
        while let Some(waiter) = queue.ahead.pop_front().or_else(|| queue.behind.pop_front()) {
            if waiter.send(()).is_ok() {
                return;
            }
        }
        queue.free += 1;
    }
}

/// A running slot, handed on once it drops.
struct Running(Arc<Turns>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// A guest waiting for a running slot. One that stops waiting hands on a slot it was given too late to take.
struct Waiting {
    turns: Arc<Turns>,
    receiver: oneshot::Receiver<()>,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.receiver.close();
        if self.receiver.try_recv().is_ok() {
            self.turns.release();
        }
    }
}

async fn acquire(budget: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    budget.clone().acquire_owned().await.expect("the runner never closes its budgets")
}
