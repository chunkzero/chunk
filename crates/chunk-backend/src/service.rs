use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
};

#[cfg(test)]
use crate::engine::Limits;
use crate::engine::{Cancellation, DeploymentId, Json};
use bytes::Bytes;
use chunk_contract::{Deployment, DomainManifest, FunctionKind, validate_wire_value};
use chunk_store::{Revision, Snapshot, Storage};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc as queue, oneshot, watch};

use crate::{
    ActionEffects, ActionHandle, ActionId, Error, Result, SendBudget,
    actor::Actor,
    limits::{Budgets, EngineQueue, Limit, REQUEST_OVERHEAD},
};

/// Admission is bounded by [`Budgets::requests`]; this only bounds the channel's own memory.
const EVENTS: usize = 65_536;
/// Engines beyond this, for queries and for mutations each, rarely pay for their memory: one per core, up to four.
const MAX_WORKERS: usize = 4;

fn default_workers() -> usize {
    std::thread::available_parallelism().map_or(1, std::num::NonZero::get).min(MAX_WORKERS)
}

#[derive(Clone)]
pub struct Call {
    pub deployment: DeploymentId,
    pub function: String,
    pub arguments: Json,
    pub caller: Json,
}

impl Call {
    /// Input bytes a request for this call charges against admission.
    pub(crate) fn bytes(&self) -> usize {
        self.function.len() + self.arguments.as_str().len() + self.caller.as_str().len()
    }

    pub(crate) fn validate_limit(&self, name_limit: usize) -> Result<()> {
        if self.function.is_empty() || self.function.len() > name_limit {
            return Err(Error::Invalid("function name"));
        }
        for value in [&self.arguments, &self.caller] {
            if value.as_str().len() > 1024 * 1024 {
                return Err(Error::Invalid("input limit"));
            }
            validate_wire_value(&serde_json::from_str(value.as_str())?).map_err(Error::Invalid)?;
        }
        Ok(())
    }
}

pub(crate) fn validate_operation(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 256 || id.starts_with(crate::system::OPERATION_PREFIX) {
        return Err(Error::Invalid("operation identity"));
    }
    Ok(())
}

/// A result whose revision has reached durable storage.
#[derive(Debug, Clone)]
pub struct Update {
    pub revision: Revision,
    pub json: Arc<str>,
}

#[derive(Debug, Clone)]
pub struct GroupUpdate {
    pub revision: Revision,
    /// Each query's JSON result, shared with every other group subscribed to the same query.
    pub results: Vec<Result<Bytes>>,
    /// Changes whenever `results` do.
    pub version: u64,
}

/// The revisions at which a group's published update holds: from the latest evaluation of any of its results until
/// the revision before a commit invalidates one, or the durable revision while none did.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Hold {
    pub version: u64,
    pub from: Revision,
    pub until: Option<Revision>,
}

pub(crate) struct Request<T> {
    pub cancellation: Cancellation,
    pub queued: crate::timing::Timer,
    reply: oneshot::Sender<Result<T>>,
    permit: OwnedSemaphorePermit,
    /// Request memory held by a reply retained until its revision is durable.
    retained: Option<OwnedSemaphorePermit>,
}

impl<T> Request<T> {
    pub(crate) fn new(
        cancellation: Cancellation,
        reply: oneshot::Sender<Result<T>>,
        permit: OwnedSemaphorePermit,
    ) -> Self {
        Self { cancellation, queued: crate::timing::Timer::start(), reply, permit, retained: None }
    }

    pub fn retain(&mut self, permit: OwnedSemaphorePermit) {
        self.retained = Some(permit);
    }

    pub fn finish(self, result: Result<T>) {
        let _ = self.reply.send(result);
    }

    /// Replies with `result`, returning the request's admission for the caller to hold while its work runs on.
    pub fn finish_holding(self, result: Result<T>) -> OwnedSemaphorePermit {
        let _ = self.reply.send(result);
        self.permit
    }
}

/// Whether a deployment accepts calls, and the work it still waits on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Readiness {
    pub ready: bool,
    pub pending: Vec<chunk_store::PendingWork>,
}

pub(crate) enum Command {
    Catalog {
        id: DeploymentId,
        scope: crate::CommandScope,
        caller: Json,
        reply: Request<crate::CommandCatalog>,
    },
    Suggest {
        id: DeploymentId,
        request: crate::CommandSuggestionRequest,
        caller: Json,
        reply: Request<Vec<String>>,
    },
    DomainManifest {
        id: DeploymentId,
        reply: Request<Option<DomainManifest>>,
    },
    Functions {
        id: DeploymentId,
        reply: Request<BTreeMap<String, FunctionKind>>,
    },
    Contract {
        id: DeploymentId,
        reply: Request<Arc<Deployment>>,
    },
    JobStatus {
        id: String,
        caller: Json,
        reply: Request<chunk_store::Job>,
    },
    WakeHandoff {
        reply: Request<chunk_store::WakeHandoff>,
    },
    JobControl {
        command: chunk_store::JobCommand,
        reply: Request<Arc<chunk_store::Jobs>>,
    },
    PrepareAction {
        reply: Request<ActionId>,
    },
    ActionIdentity {
        id: ActionId,
        reply: Request<crate::ActionIdentity>,
    },
    OwnedIdentity {
        id: ActionId,
        owner: [u8; 32],
        request: Option<crate::CommandRequest>,
        reply: Request<crate::CommandIdentity>,
    },
    StartAction {
        purpose: crate::commands::Purpose,
        id: ActionId,
        call: Call,
        reply: Request<ActionHandle>,
    },
    Install {
        deployment: Arc<Deployment>,
        reply: Request<()>,
    },
    Ready {
        id: DeploymentId,
        reply: Request<()>,
    },
    Readiness {
        id: DeploymentId,
        reply: Request<Readiness>,
    },
    #[cfg(test)]
    Register {
        id: DeploymentId,
        module: Vec<u8>,
        limits: Limits,
        reply: Request<()>,
    },
    Release {
        id: DeploymentId,
        reply: Request<bool>,
    },
    CheckDeployment {
        id: DeploymentId,
        reply: Request<()>,
    },
    Deployments {
        reply: Request<Vec<DeploymentId>>,
    },
    #[cfg(test)]
    Staged {
        reply: Request<usize>,
    },
    Query {
        call: Call,
        reply: Request<Update>,
    },
    Mutate {
        operation: String,
        call: Call,
        reply: Request<Update>,
    },
    Subscribe {
        calls: Vec<Call>,
        reply: Request<GroupSubscription>,
    },
}

impl Command {
    pub fn reject(self, error: Error) {
        match self {
            Self::Catalog { reply, .. } => reply.finish(Err(error)),
            Self::Suggest { reply, .. } => reply.finish(Err(error)),
            Self::DomainManifest { reply, .. } => reply.finish(Err(error)),
            Self::Functions { reply, .. } => reply.finish(Err(error)),

            Self::Contract { reply, .. } => reply.finish(Err(error)),
            Self::JobStatus { reply, .. } => reply.finish(Err(error)),
            Self::WakeHandoff { reply } => reply.finish(Err(error)),
            Self::JobControl { reply, .. } => reply.finish(Err(error)),
            Self::PrepareAction { reply } => reply.finish(Err(error)),
            Self::ActionIdentity { reply, .. } => reply.finish(Err(error)),
            Self::OwnedIdentity { reply, .. } => reply.finish(Err(error)),
            Self::StartAction { reply, .. } => reply.finish(Err(error)),
            Self::Install { reply, .. } | Self::Ready { reply, .. } | Self::CheckDeployment { reply, .. } => {
                reply.finish(Err(error));
            }
            Self::Readiness { reply, .. } => reply.finish(Err(error)),
            #[cfg(test)]
            Self::Register { reply, .. } => reply.finish(Err(error)),
            Self::Release { reply, .. } => reply.finish(Err(error)),
            Self::Deployments { reply } => reply.finish(Err(error)),
            #[cfg(test)]
            Self::Staged { reply } => reply.finish(Err(error)),
            Self::Query { reply, .. } | Self::Mutate { reply, .. } => reply.finish(Err(error)),
            Self::Subscribe { reply, .. } => reply.finish(Err(error)),
        }
    }
}

pub(crate) enum Event {
    Scheduled {
        command: chunk_store::JobCommand,
        result: Result<Arc<chunk_store::Jobs>>,
    },
    ActionPlatform {
        id: ActionId,
        sequence: u32,
        request: Json,
        reply: Request<Arc<str>>,
    },
    ActionFinished {
        id: ActionId,
        result: Result<Arc<str>>,
    },
    ActionTransaction {
        id: ActionId,
        sequence: u32,
        mode: crate::engine::Mode,
        function: String,
        arguments: Json,
        reply: Request<Update>,
    },
    Prepared {
        operation: String,
        result: Result<chunk_store::RetryContext>,
    },
    Request {
        command: Box<Command>,
        admitted: std::time::Instant,
    },
    Committed {
        operation: String,
        result: Result<(Update, Snapshot, Option<Arc<chunk_store::Jobs>>)>,
    },
    Installed {
        result: Result<(Snapshot, crate::commit::Stored)>,
    },
    /// One item of pending work ran.
    Worked {
        id: u64,
        result: Result<(Snapshot, crate::commit::Stored)>,
    },
    /// The next batch of a backfill, read for a worker to transform.
    BackfillRead {
        id: u64,
        batch: chunk_store::Backfill,
    },
    /// A worker transformed a backfill batch.
    Computed(Box<crate::actor::Computed>),
    Released {
        result: Result<(bool, crate::commit::Stored)>,
    },
    Evaluated(Box<crate::actor::Evaluated>),
    /// System commits up to `revision` that precede every app commit not yet acknowledged,
    /// and a snapshot that includes them.
    System {
        count: u64,
        revision: Revision,
        snapshot: Result<Snapshot>,
    },
    /// The commit thread failed and commits nothing more.
    Failed,
    Wake,
}

struct Owner {
    environment: String,
    moves: crate::moves::Slot,
    secrets: crate::effects::SecretSlot,
    events: queue::Sender<Event>,
    memory: Arc<Semaphore>,
    /// The request budget `memory` started with.
    requests: usize,
    send: SendBudget,
    queue: Arc<EngineQueue>,
    lane: Arc<crate::system::Lane>,
    activity: chunk_service::Activity,
    /// The HTTP requests running at once: half of the live actions, leaving the rest to players.
    http: Semaphore,
    stopped: Arc<AtomicBool>,
    thread: std::sync::Mutex<Option<JoinHandle<()>>>,
    retirements: Retirements,
}

/// A thread that runs the backend's retirements, so they finish whichever task or runtime started them. It ends when
/// the backend is dropped.
struct Retirements {
    runtime: tokio::runtime::Handle,
    _shutdown: oneshot::Sender<()>,
}

impl Retirements {
    fn start() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_time().build()?;
        let handle = runtime.handle().clone();
        let (shutdown, closed) = oneshot::channel::<()>();
        std::thread::Builder::new().name("chunk-retire".into()).spawn(move || {
            runtime.block_on(async {
                let _ = closed.await;
            });
        })?;
        Ok(Self { runtime: handle, _shutdown: shutdown })
    }
}

impl Owner {
    fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        // A full queue already guarantees the engine will wake and see shutdown.
        let _ = self.events.try_send(Event::Wake);
        // Joining under the lock makes concurrent callers wait for the same drain.
        let mut thread = self.thread.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(thread) = thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Cloneable ingress to one environment engine. Admission is bounded, including
/// requests waiting for durability. Dropping the last handle drains accepted
/// commits and joins both threads; use a blocking task when dropping from async code.
#[derive(Clone)]
pub struct Backend(Arc<Owner>);

/// Request memory [`Backend::charge_request`] charged for a payload its caller holds until it hands the payload to a
/// request, such as [`Backend::start_command`], which takes the charge over.
pub struct RequestCharge(OwnedSemaphorePermit);

impl Backend {
    /// Holds ingress without an actor so tests can inspect admission before dequeue.
    #[cfg(test)]
    pub(crate) fn held_ingress() -> (Self, queue::Receiver<Event>, Arc<Semaphore>) {
        let (events, incoming) = queue::channel(EVENTS);
        let budgets = Budgets::testing();
        let memory = Arc::new(Semaphore::new(budgets.requests));
        let backend = Self(Arc::new(Owner {
            environment: "test".into(),
            moves: Arc::default(),
            secrets: crate::effects::SecretSlot::default(),
            events,
            memory: memory.clone(),
            requests: budgets.requests,
            send: SendBudget::new(budgets.sends),
            queue: Arc::default(),
            lane: Arc::new(crate::system::Lane::new(budgets.system)),
            activity: chunk_service::Activity::default(),
            http: Semaphore::new(1),
            stopped: Arc::default(),
            thread: std::sync::Mutex::new(None),
            retirements: Retirements::start().expect("retirement thread"),
        }));
        (backend, incoming, memory)
    }

    /// Storage must hold the environment's exclusive writer authority. Construction waits for the initial snapshot and engine.
    /// # Errors
    /// Reports thread, snapshot or engine initialization failures.
    pub fn new(environment: String, store: Box<dyn Storage>) -> Result<Self> {
        Self::with_action_effects(environment.clone(), store, ActionEffects::new(environment)?)
    }

    /// Construct with `effects`, which bind the exact environment and select the variables deployments read, and
    /// budgets sized from the machine's memory.
    /// # Errors
    /// Reports invalid scope, thread, snapshot or engine initialization failures.
    pub fn with_action_effects(environment: String, store: Box<dyn Storage>, effects: ActionEffects) -> Result<Self> {
        Self::with_budgets(environment, store, effects, Budgets::detect(None))
    }

    /// Starts with exactly `readers` query engines and `writers` mutation engines.
    #[cfg(test)]
    pub(crate) fn with_workers(
        environment: String,
        store: Box<dyn Storage>,
        readers: usize,
        writers: usize,
    ) -> Result<Self> {
        let effects = ActionEffects::new(environment.clone())?;
        Self::start(environment, store, effects, (readers, writers), Budgets::testing())
    }

    /// Starts with `budgets`. The store's job and cache limits are its own, set before it is handed over.
    /// # Errors
    /// Reports what [`Self::with_action_effects`] does.
    pub fn with_budgets(
        environment: String,
        store: Box<dyn Storage>,
        effects: ActionEffects,
        budgets: Budgets,
    ) -> Result<Self> {
        Self::start(environment, store, effects, (default_workers(), default_workers()), budgets)
    }

    /// The request memory budget admission charges.
    #[cfg(test)]
    pub(crate) fn request_memory(&self) -> Arc<Semaphore> {
        self.0.memory.clone()
    }

    fn start(
        environment: String,
        store: Box<dyn Storage>,
        effects: ActionEffects,
        workers: (usize, usize),
        budgets: Budgets,
    ) -> Result<Self> {
        effects.validate_environment(&environment)?;
        if environment.is_empty() || environment.len() > 128 {
            return Err(Error::Invalid("environment identity"));
        }
        let moves = effects.moves.clone();
        let secrets = effects.secrets.clone();
        let http = (crate::actor::action_limit(&effects.executor, &budgets) / 2).max(1);
        let (events, incoming) = queue::channel(EVENTS);
        let engine_queue = Arc::new(EngineQueue::default());
        let dequeued = engine_queue.clone();
        let memory = Arc::new(Semaphore::new(budgets.requests));
        let retained = memory.clone();
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        let outgoing = events.clone();
        let (ready, initialized) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new().name("chunk-environment".into()).spawn(move || {
            match Actor::new(store, outgoing, effects, budgets, workers, dequeued, retained) {
                Ok(actor) => {
                    if ready.send(Ok((actor.lane(), actor.activity(), actor.retiring()))).is_ok() {
                        actor.run(incoming, &stop);
                    }
                }
                Err(error) => {
                    let _ = ready.send(Err(error));
                }
            }
        })?;
        let retirements = Retirements::start()?;
        let (lane, activity, retiring) = match initialized.recv().map_err(|_| Error::Closed).and_then(|ready| ready) {
            Ok(ready) => ready,
            Err(error) => {
                let _ = thread.join();
                return Err(error);
            }
        };
        let owner = Arc::new(Owner {
            environment,
            moves,
            secrets,
            events,
            memory,
            requests: budgets.requests,
            send: SendBudget::new(budgets.sends),
            queue: engine_queue,
            lane,
            activity,
            http: Semaphore::new(http),
            stopped,
            thread: std::sync::Mutex::new(Some(thread)),
            retirements,
        });
        let backend = Self(owner);
        for id in retiring {
            backend.spawn_retirement(id, None);
        }
        Ok(backend)
    }

    /// Serves the moves actions ask for with `moves`, instead of any served before. Until then, an action's move fails.
    pub fn serve_moves(&self, moves: Arc<dyn crate::PlayerMoves>) {
        *self.0.moves.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(moves);
    }

    /// Replaces the environment's secrets. Actions and commands that start afterwards read `secrets` in `ctx.env`;
    /// running ones keep the secrets they started with.
    pub fn set_secrets(&self, secrets: crate::Secrets) {
        self.0.secrets.set(secrets);
    }

    /// Stops admitting requests, drains accepted commits and joins both threads,
    /// even while other handles exist; their later requests fail with
    /// [`Error::Closed`]. Blocks, so call it from a blocking task in async code.
    pub fn stop(&self) {
        self.0.stop();
    }

    /// Work that keeps the environment awake: each action, hook, command and job from launch until its worker ends, and
    /// what embedders record, such as a gateway reporting connections.
    #[must_use]
    pub fn activity(&self) -> &chunk_service::Activity {
        &self.0.activity
    }

    #[must_use]
    pub fn environment(&self) -> &str {
        &self.0.environment
    }

    /// The native system module's handle to this environment's store.
    #[must_use]
    pub fn system(&self) -> crate::System {
        crate::System::new(self.clone(), self.0.lane.clone())
    }

    /// Installs a deployment, then waits until it is [ready](Self::ready).
    /// # Errors
    /// Fails like [`Self::install`] and [`Self::ready`].
    pub async fn deploy(&self, deployment: Deployment) -> Result<()> {
        let id = DeploymentId::new(&deployment.id)?;
        self.install(deployment).await?;
        self.ready(id).await
    }

    /// Validates and durably retains a deployment, applying its schema at a commit barrier: its migration journal's
    /// new entries, or without journals its new tables and optional fields. The work it waits on, such as building
    /// its indexes and backfilling its migrations, then runs in the background, and the deployment accepts calls
    /// once that is done. Installing a resident deployment that is not ready installs it again and
    /// retries its failed work. Restart reloads retained bundles and resumes their work.
    /// # Errors
    /// Rejects incompatible metadata, invalid modules, pending commits or retention limits.
    pub async fn install(&self, deployment: Deployment) -> Result<()> {
        deployment.validate().map_err(Error::Invalid)?;
        let bytes = serde_json::to_vec(&deployment)?.len() + deployment.module.len();
        self.submit_sized(bytes, |reply| Command::Install { deployment: Arc::new(deployment), reply }).await
    }

    /// Waits until the resident deployment `id` accepts calls.
    /// # Errors
    /// Reports unknown or released deployments and work that failed.
    pub async fn ready(&self, id: DeploymentId) -> Result<()> {
        self.submit(|reply| Command::Ready { id, reply }).await
    }

    /// Whether the resident deployment `id` accepts calls, and the work it waits on.
    /// # Errors
    /// Reports unknown deployments or an unavailable service.
    pub async fn readiness(&self, id: DeploymentId) -> Result<Readiness> {
        self.submit(|reply| Command::Readiness { id, reply }).await
    }

    pub(crate) async fn submit<T>(&self, make: impl FnOnce(Request<T>) -> Command) -> Result<T> {
        self.submit_sized(0, make).await
    }

    /// Admits a request carrying `bytes` of input until it replies.
    pub(crate) async fn submit_sized<T>(&self, bytes: usize, make: impl FnOnce(Request<T>) -> Command) -> Result<T> {
        let RequestCharge(permit) = self.charge_request(bytes)?;
        self.submit_charged(permit, make).await
    }

    /// Charges `bytes` of payload its caller holds against request admission, until the charge drops or a request
    /// takes it over.
    /// # Errors
    /// Reports exhausted request memory.
    pub fn charge_request(&self, bytes: usize) -> Result<RequestCharge> {
        let cost = u32::try_from(REQUEST_OVERHEAD + bytes).map_err(|_| Limit::RequestMemory.exceeded())?;
        let permit = self.0.memory.clone().try_acquire_many_owned(cost).map_err(|_| Limit::RequestMemory.exceeded())?;
        Ok(RequestCharge(permit))
    }

    /// Bytes of request memory held by charges and by requests until they reply.
    #[must_use]
    pub fn request_bytes(&self) -> usize {
        self.0.requests - self.0.memory.available_permits()
    }

    /// The budget outgoing sync messages are charged against.
    #[must_use]
    pub fn send_budget(&self) -> &SendBudget {
        &self.0.send
    }

    /// `charge`, grown to admit a request carrying `bytes` of input.
    pub(crate) fn cover(&self, RequestCharge(mut permit): RequestCharge, bytes: usize) -> Result<OwnedSemaphorePermit> {
        if !Arc::ptr_eq(permit.semaphore(), &self.0.memory) {
            return Err(Error::Invalid("the charge belongs to another backend"));
        }
        let more = (REQUEST_OVERHEAD + bytes).saturating_sub(permit.num_permits());
        if more > 0 {
            let more = u32::try_from(more).map_err(|_| Limit::RequestMemory.exceeded())?;
            let more = self.0.memory.clone().try_acquire_many_owned(more);
            permit.merge(more.map_err(|_| Limit::RequestMemory.exceeded())?);
        }
        Ok(permit)
    }

    /// Submits a request whose admission `permit` holds until it replies.
    pub(crate) async fn submit_charged<T>(
        &self,
        permit: OwnedSemaphorePermit,
        make: impl FnOnce(Request<T>) -> Command,
    ) -> Result<T> {
        if self.0.stopped.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        self.0.queue.enter()?;
        let cancellation = Cancellation::default();
        let (reply, response) = oneshot::channel();
        let request = Request::new(cancellation.clone(), reply, permit);
        let event = Event::Request { command: Box::new(make(request)), admitted: std::time::Instant::now() };
        self.0.events.try_send(event).map_err(|error| {
            self.0.queue.leave();
            match error {
                queue::error::TrySendError::Full(_) => Limit::EngineQueue.exceeded(),
                queue::error::TrySendError::Closed(_) => Error::Closed,
            }
        })?;
        let mut cancel = CancelOnDrop { cancellation, events: Some(&self.0.events) };
        let result = response.await;
        cancel.events = None;
        result.map_err(|_| Error::Closed)?
    }

    /// Loads `module` as deployment `id`, without a contract.
    /// # Errors
    /// Rejects duplicates, invalid modules and excess resident versions.
    #[cfg(test)]
    pub async fn register(&self, id: DeploymentId, module: Vec<u8>, limits: Limits) -> Result<()> {
        self.submit(|reply| Command::Register { id, module, limits, reply }).await
    }

    /// # Errors
    /// Rejects release while mutations or live subscriptions still reference the version.
    pub async fn release(&self, id: DeploymentId) -> Result<bool> {
        self.submit(|reply| Command::Release { id, reply }).await
    }

    /// Retires `id`. One commit cancels its jobs and durably records it as retiring, and only then does the backend
    /// refuse its new calls, reads and subscriptions with [`Error::Retired`] and close its subscriptions, so a restart
    /// keeps refusing its work, never runs its jobs and completes the retirement itself. A job scheduled later by work
    /// admitted earlier is cancelled when it commits. Waits for the running mutations and actions, then releases the
    /// version. Returns whether it was resident.
    /// # Errors
    /// Reports an unavailable service or a failure to release.
    pub async fn retire(&self, id: DeploymentId) -> Result<bool> {
        let (done, finished) = oneshot::channel();
        self.spawn_retirement(id, Some(done));
        finished.await.map_err(|_| Error::Closed)?
    }

    /// Runs the retirement of `id` on the backend's own thread until it releases the version or the backend is dropped,
    /// whatever happens to the caller waiting on `done`.
    fn spawn_retirement(&self, id: DeploymentId, done: Option<oneshot::Sender<Result<bool>>>) {
        let owner = Arc::downgrade(&self.0);
        self.0.retirements.runtime.spawn(async move {
            let mut cancelled = false;
            let result = loop {
                let Some(owner) = owner.upgrade() else { return };
                let step = Self(owner).retire_step(&id, &mut cancelled).await;
                if let Some(resident) = step.transpose() {
                    break resident;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            };
            if let Some(done) = done {
                let _ = done.send(result);
            }
        });
    }

    /// One attempt to commit the retirement of `id`, then to release it; `None` while either is busy or overloaded.
    async fn retire_step(&self, id: &DeploymentId, cancelled: &mut bool) -> Result<Option<bool>> {
        if !*cancelled {
            match self.cancel_deployment_jobs(id.clone()).await {
                Ok(()) => *cancelled = true,
                Err(Error::Busy | Error::Overloaded(_)) => return Ok(None),
                Err(error) => return Err(error),
            }
        }
        match self.release(id.clone()).await {
            Err(Error::Busy | Error::Overloaded(_)) => Ok(None),
            result => result.map(Some),
        }
    }

    /// The deployments resident beside each other, oldest install first, including one being released.
    /// # Errors
    /// Reports an unavailable service.
    pub async fn deployments(&self) -> Result<Vec<DeploymentId>> {
        self.submit(|reply| Command::Deployments { reply }).await
    }

    /// Waits until at least `count` mutations are staged and not yet durable.
    #[cfg(test)]
    pub(crate) async fn staged(&self, count: usize) {
        while self.submit(|reply| Command::Staged { reply }).await.unwrap() < count {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    }

    /// Checks that the exact deployment is resident and accepting calls.
    /// # Errors
    /// Reports unknown deployments, release in progress or unavailable service.
    pub async fn check_deployment(&self, id: DeploymentId) -> Result<()> {
        self.submit(|reply| Command::CheckDeployment { id, reply }).await
    }

    /// Prepares the identity of one action or hook, valid until it starts or 24 hours pass. Allocate once per
    /// business invocation and reuse the ID after a lost reply.
    /// # Errors
    /// Reports a full retention budget, exhausted invocation identities or unavailable service.
    pub async fn allocate_action_id(&self) -> Result<ActionId> {
        self.submit(|reply| Command::PrepareAction { reply }).await
    }

    /// Acceptance retains the deployment and starts at most one action for this
    /// identity. Duplicate requests attach to the same scope/result. Acceptance
    /// and results are ephemeral; stale or retired identities are never restarted.
    /// # Errors
    /// Rejects unknown identities, mismatched requests, inaccessible functions or
    /// exhausted capacity. Dropping an acceptance future cancels its scope.
    pub async fn start_action(&self, id: ActionId, call: Call) -> Result<ActionHandle> {
        call.validate_limit(256)?;
        let bytes = id.incarnation.len() + call.bytes();
        self.submit_sized(bytes, |reply| Command::StartAction {
            purpose: crate::commands::Purpose::Function,
            id,
            call,
            reply,
        })
        .await
    }

    /// Looks up native hook descriptors in the exact retained deployment.
    /// # Errors
    /// Rejects unknown or releasing deployments.
    pub async fn domain_manifest(&self, id: DeploymentId) -> Result<Option<DomainManifest>> {
        self.submit(|reply| Command::DomainManifest { id, reply }).await
    }

    /// The kind of each public function in the exact retained deployment.
    /// # Errors
    /// Rejects unknown or releasing deployments.
    pub async fn functions(&self, id: DeploymentId) -> Result<BTreeMap<String, FunctionKind>> {
        self.submit(|reply| Command::Functions { id, reply }).await
    }

    /// The contract of the exact retained deployment.
    pub(crate) async fn contract(&self, id: DeploymentId) -> Result<Arc<Deployment>> {
        self.submit(|reply| Command::Contract { id, reply }).await
    }

    /// Waits for a place among the HTTP requests running at once.
    pub(crate) async fn http_permit(&self) -> Result<tokio::sync::SemaphorePermit<'_>> {
        self.0.http.acquire().await.map_err(|_| Error::Closed)
    }

    /// Starts the action of an HTTP route, as [`Self::start_action`] does.
    pub(crate) async fn start_http(&self, id: ActionId, call: Call) -> Result<ActionHandle> {
        call.validate_limit(512)?;
        let bytes = id.incarnation.len() + call.bytes();
        self.submit_sized(bytes, |reply| Command::StartAction {
            purpose: crate::commands::Purpose::Http,
            id,
            call,
            reply,
        })
        .await
    }

    /// Starts the hook `call` names under an identity from [`Self::allocate_action_id`], as
    /// [`Self::start_action`] starts an action.
    /// # Errors
    /// Rejects identities this backend didn't allocate, mismatched requests, unknown hooks, untrusted hook context or
    /// exhausted capacity. Dropping an acceptance future cancels its scope.
    pub async fn start_hook(&self, id: ActionId, call: Call) -> Result<ActionHandle> {
        call.validate_limit(512)?;
        let bytes = id.incarnation.len() + call.bytes();
        self.submit_sized(bytes, |reply| Command::StartAction {
            purpose: crate::commands::Purpose::Hook,
            id,
            call,
            reply,
        })
        .await
    }

    /// Resolves an identity from [`Self::allocate_action_id`] without consulting any deployment, so a retry can route
    /// to the action or hook it started even after the deployment's release.
    /// # Errors
    /// Returns unknown for an identity from another incarnation, one never issued, or one whose outcome is gone.
    pub async fn action_identity(&self, id: ActionId) -> Result<crate::ActionIdentity> {
        let bytes = id.incarnation.len();
        self.submit_sized(bytes, |reply| Command::ActionIdentity { id, reply }).await
    }

    /// Reads a durable job record using its originating caller authority.
    /// # Errors
    /// Rejects unknown jobs, caller mismatches and unavailable service.
    pub async fn job(&self, id: String, caller: Json) -> Result<chunk_store::Job> {
        let bytes = id.len() + caller.as_str().len();
        self.submit_sized(bytes, |reply| Command::JobStatus { id, caller, reply }).await
    }

    /// Commits `deployment`'s retirement: its pending jobs cancelled, its running ones unknown, and it recorded as
    /// retiring, which the actor then fences.
    async fn cancel_deployment_jobs(&self, deployment: DeploymentId) -> Result<()> {
        let bytes = deployment.as_str().len();
        let command = chunk_store::JobCommand::CancelDeployment { deployment: deployment.as_str().into() };
        self.submit_sized(bytes, |reply| Command::JobControl { command, reply }).await.map(|_| ())
    }

    /// Makes `deployment`'s crons the environment's, which run on it from now on, or leaves it without any. Calling it
    /// again changes nothing.
    /// # Errors
    /// Reports a busy or unavailable service, and an unknown or retiring deployment.
    pub async fn schedule_crons(&self, deployment: Option<DeploymentId>) -> Result<()> {
        let bytes = deployment.as_ref().map_or(0, |id| id.as_str().len());
        let deployment = deployment.map(|id| id.as_str().to_owned());
        let command = chunk_store::JobCommand::SetCrons { deployment };
        self.submit_sized(bytes, |reply| Command::JobControl { command, reply }).await.map(|_| ())
    }

    /// Host-adapter handoff: durably install this exact alarm before acknowledging it.
    /// # Errors
    /// Reports unavailable service.
    pub async fn wake_handoff(&self) -> Result<chunk_store::WakeHandoff> {
        self.submit(|reply| Command::WakeHandoff { reply }).await
    }

    /// Acknowledge only after the host adapter durably installed (or cleared) the alarm.
    /// # Errors
    /// Rejects stale generation/time, unsupported storage or persistence failures.
    pub async fn acknowledge_wake(&self, generation: u64, due_at: Option<i64>) -> Result<chunk_store::WakeHandoff> {
        self.submit(|reply| Command::JobControl {
            command: chunk_store::JobCommand::AcknowledgeWake { generation, due_at },
            reply,
        })
        .await
        .map(|jobs| jobs.wake.clone())
    }

    /// Reads the current view, waiting for durability if it includes staged writes.
    /// # Errors
    /// Reports admission, execution, cancellation and persistence failures.
    pub async fn query(&self, call: Call) -> Result<Update> {
        call.validate_limit(256)?;
        self.submit_sized(call.bytes(), |reply| Command::Query { call, reply }).await
    }

    /// Commits once for this operation identity and request. A lost/cancelled reply
    /// can follow a durable commit; retry using the same identity to recover it.
    /// # Errors
    /// Reports mismatched identities, admission, execution and commit failures.
    pub async fn mutate(&self, operation: String, call: Call) -> Result<Update> {
        validate_operation(&operation)?;
        call.validate_limit(256)?;
        let bytes = operation.len() + call.bytes();
        self.submit_sized(bytes, |reply| Command::Mutate { operation, call, reply }).await
    }

    /// Subscribes against the durable snapshot. Slow consumers coalesce updates;
    /// every delivered result belongs to a durable revision.
    /// # Errors
    /// Reports invalid queries, execution failures or the subscription capacity limit.
    pub async fn subscribe(&self, call: Call) -> Result<Subscription> {
        Ok(Subscription(self.subscribe_group(vec![call]).await?))
    }

    /// Publishes all queries against one durable snapshot. Query errors retain
    /// dependencies and may recover on later updates without closing the group.
    /// # Errors
    /// Rejects invalid calls, non-query functions and oversized groups.
    pub async fn subscribe_group(&self, calls: Vec<Call>) -> Result<GroupSubscription> {
        if calls.is_empty() || calls.len() > 16 {
            return Err(Error::Invalid("query group limit"));
        }
        let mut input = 0;
        for call in &calls {
            call.validate_limit(256)?;
            input += call.arguments.as_str().len() + call.caller.as_str().len();
        }
        if input > 1024 * 1024 {
            return Err(Error::Invalid("query group input limit"));
        }
        let bytes = calls.iter().map(Call::bytes).sum();
        self.submit_sized(bytes, |reply| Command::Subscribe { calls, reply }).await
    }
}

/// Cancels a request once its caller stops waiting. A caller that leaves before the reply also wakes the actor, so work
/// queued for it, such as an action start waiting for capacity, releases its admission.
struct CancelOnDrop<'a> {
    cancellation: Cancellation,
    events: Option<&'a queue::Sender<Event>>,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        self.cancellation.cancel();
        if let Some(events) = self.events {
            // A full queue already guarantees the actor will wake.
            let _ = events.try_send(Event::Wake);
        }
    }
}

pub struct GroupSubscription {
    receiver: watch::Receiver<Result<GroupUpdate>>,
    initial: bool,
    progress: Progress,
}

impl GroupSubscription {
    pub(crate) fn new(
        receiver: watch::Receiver<Result<GroupUpdate>>,
        hold: watch::Receiver<Option<Hold>>,
        durable: watch::Receiver<Revision>,
    ) -> Self {
        Self { receiver, initial: true, progress: Progress { hold, durable } }
    }

    /// Follows the later durable revisions at which this group's results hold.
    #[must_use]
    pub fn progress(&self) -> Progress {
        self.progress.clone()
    }

    /// Returns the initial result, then waits for changed results or an error.
    /// # Errors
    /// Reports execution, commit failure or backend shutdown.
    pub async fn next(&mut self) -> Result<GroupUpdate> {
        if !std::mem::take(&mut self.initial) {
            self.receiver.changed().await.map_err(|_| Error::Closed)?;
        }
        self.receiver.borrow_and_update().clone()
    }
}

/// Tells a group's subscriber how far its results hold at later durable revisions, without waking it for each commit
/// unless it waits.
#[derive(Clone)]
pub struct Progress {
    hold: watch::Receiver<Option<Hold>>,
    durable: watch::Receiver<Revision>,
}

impl Progress {
    /// The latest durable revision at which the update with `version` holds, if it still holds at any.
    pub fn holds(&mut self, version: u64) -> Option<Revision> {
        // The durable revision is announced after the holds it affects, so it is read first.
        let durable = *self.durable.borrow_and_update();
        let hold = (*self.hold.borrow_and_update()).filter(|hold| hold.version == version)?;
        let last = hold.until.map_or(durable, |until| until.min(durable));
        (last >= hold.from).then_some(last)
    }

    /// Waits until the durable revision passes `revision`.
    pub async fn durable_after(&mut self, revision: Revision) {
        if self.durable.wait_for(|durable| *durable > revision).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// Waits for a commit, or a change in how far the results hold, since [`Self::holds`] last looked.
    pub async fn changed(&mut self) {
        let changed = tokio::select! {
            changed = self.durable.changed() => changed,
            changed = self.hold.changed() => changed,
        };
        if changed.is_err() {
            // The group or backend is gone, which its results report.
            std::future::pending::<()>().await;
        }
    }
}

pub struct Subscription(GroupSubscription);

impl Subscription {
    /// Returns the first result and subsequent changes. Data-dependent errors may
    /// recover on the next call; storage failure and shutdown close the subscription.
    /// # Errors
    /// Reports execution, storage failure or shutdown.
    pub async fn next(&mut self) -> Result<Update> {
        let mut group = self.0.next().await?;
        let json = group.results.remove(0)?;
        let json = std::str::from_utf8(&json).map_err(|_| Error::Invalid("query result encoding"))?;
        Ok(Update { revision: group.revision, json: json.into() })
    }
}
