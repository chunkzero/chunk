//! The runner's instance budgets. A live guest, running or parked on its core's reply, holds memory, so live guests are
//! bounded in all and per environment and class. Only a running guest holds a turn on the runner's CPUs: it gives the
//! turn up while parked, or once it has run a quantum, and waits its turn, first come first served, to continue.

use std::{
    pin::Pin,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use chunk_proto::runner::v1::Class;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::tenants::Tenant;

/// How long a busy guest runs before it lets a waiting one take its turn.
const QUANTUM: Duration = Duration::from_millis(50);

pub(crate) struct Slots {
    live: Arc<Semaphore>,
    /// The live slots actions may hold, half of them, so actions parked on slow effects leave the rest to queries and
    /// mutations.
    actions: Arc<Semaphore>,
    running: Arc<Semaphore>,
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
            running: Arc::new(Semaphore::new(running)),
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
    running: Arc<Semaphore>,
    /// The running slot and when it was taken, while the guest holds one.
    held: Mutex<Option<(OwnedSemaphorePermit, Instant)>>,
}

impl Turn {
    async fn take(running: Arc<Semaphore>) -> Self {
        let turn = Self(Arc::new(TurnState { running, held: Mutex::default() }));
        turn.resume().await;
        turn
    }

    /// Gives the running slot up, while the guest is parked.
    pub fn park(&self) {
        self.held().take();
    }

    /// Waits for a running slot.
    pub async fn resume(&self) {
        let permit = acquire(&self.0.running).await;
        *self.held() = Some((permit, Instant::now()));
    }

    /// Once the guest has run a quantum, a wait at the back of the line for its next turn.
    pub fn preempt(&self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        if self.held().as_ref().is_none_or(|(_, since)| since.elapsed() < QUANTUM) {
            return None;
        }
        let turn = self.clone();
        Some(Box::pin(async move {
            turn.park();
            tokio::task::yield_now().await;
            turn.resume().await;
        }))
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Option<(OwnedSemaphorePermit, Instant)>> {
        self.0.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

async fn acquire(budget: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    budget.clone().acquire_owned().await.expect("the runner never closes its budgets")
}
