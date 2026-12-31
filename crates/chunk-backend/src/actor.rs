use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crate::engine::{Cancellation, DeploymentId, Execution, Limits, Mode};
use chunk_contract::{Deployment, Function, FunctionKind, Visibility};
use chunk_store::{Operation, Revision, Storage, Write};
use tokio::sync::mpsc;

use crate::{
    Error, Result,
    commit::{Committer, Job},
    engine::Engine,
    evaluate::{Target, evaluate},
    limits::EngineQueue,
    reads::{Change, View},
    service::{Call, Command, Event, Request, Update},
    timing::{Phase, Timer},
};

mod actions;
mod commands;
mod deployments;
mod index;
mod jobs;
mod migrations;
mod occ;
mod pipeline;
mod queries;
mod readiness;
mod subscriptions;
mod watches;
mod workers;

pub(crate) use actions::limit as action_limit;

pub(crate) use workers::{Computed, Evaluated};

/// How many deployments the backend holds at once.
pub const MAX_DEPLOYMENTS: usize = 16;

/// How long a mutation may wait before new ones are refused.
#[cfg(not(test))]
const COMMIT_WAIT: Duration = crate::limits::QUEUE_WAIT;
/// Tests hold commits at gates, which a stalled machine can stretch far past the real limit.
#[cfg(test)]
const COMMIT_WAIT: Duration = Duration::from_secs(60);

/// Where a mutation is between admission and its durable reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Its retry context is being made durable.
    Preparing,
    /// Waiting for a worker.
    Ready,
    /// Executing on a worker, as the execution numbered here.
    Running(u64),
    /// Executed, and waiting for the contended execution its writes would change to be validated first.
    Held,
    /// Staged, and waiting for its commit to become durable.
    Staged,
}

struct Mutation {
    operation: Operation,
    context: Option<chunk_store::RetryContext>,
    call: Call,
    waiters: Vec<Request<Update>>,
    state: State,
    /// When it entered its state.
    since: Instant,
    /// Executions started so far.
    executions: u32,
    /// What its last execution read, when that conflicted. It counts against the pending mutation budget while the
    /// mutation waits to run again.
    contended: Option<occ::Retained>,
}

impl Mutation {
    fn new(operation: Operation, call: Call, reply: Request<Update>) -> Self {
        Self {
            operation,
            context: None,
            call,
            waiters: vec![reply],
            state: State::Preparing,
            since: Instant::now(),
            executions: 0,
            contended: None,
        }
    }

    fn wait(&mut self, state: State) {
        self.state = state;
        self.since = Instant::now();
    }

    /// Whether it waited too long for the commit thread or a worker; running and held executions don't queue.
    fn overdue(&self) -> bool {
        matches!(self.state, State::Preparing | State::Ready | State::Staged) && self.since.elapsed() > COMMIT_WAIT
    }

    fn fail(self, error: &Error) {
        for reply in self.waiters {
            reply.finish(Err(error.clone()));
        }
    }
}

struct Pending {
    operation: String,
    revision: Revision,
    writes: Vec<Write>,
    changes: Arc<[Change]>,
    bytes: usize,
    staged: Timer,
}

pub(crate) struct Actor {
    actions: actions::Actions,
    scheduled: jobs::Scheduled,
    /// Bounds the idle wait so due jobs dispatch without another event arriving.
    timer: tokio::runtime::Runtime,
    recovering: bool,
    watches: watches::Watches,
    engine: Engine,
    /// Readies deployments' modules where they run.
    loader: crate::engine::Loader,
    /// Run queries, subscription reevaluations and backfill batches.
    readers: workers::Workers,
    /// Execute mutations.
    writers: workers::Workers,
    sources: BTreeMap<DeploymentId, Arc<workers::Source>>,
    reads: VecDeque<queries::Waiting>,
    /// Whether a subscription reevaluation goes before the next queued query.
    rerun_turn: bool,
    /// Increments when staged writes roll back, so queries that read them run again.
    epoch: u64,
    versions: BTreeMap<DeploymentId, Option<Arc<Deployment>>>,
    /// The resident deployments, oldest install first.
    installed: Vec<DeploymentId>,
    /// Resident deployments being retired, which accept no work.
    retired: BTreeSet<DeploymentId>,
    /// Resident deployments that wait on work, refusing calls until it is done.
    unready: BTreeSet<DeploymentId>,
    work: readiness::Work,
    deploying: Option<(Arc<Deployment>, Request<()>)>,
    releasing: Option<(DeploymentId, Request<bool>)>,
    view: Arc<View>,
    catalogs: BTreeMap<(DeploymentId, String), commands::CachedCatalog>,
    committer: Committer,
    outstanding: usize,
    mutations: BTreeMap<String, Mutation>,
    occ: occ::Occ,
    pending: VecDeque<Pending>,
    pending_bytes: usize,
    deferred: VecDeque<(Update, Request<Update>)>,
    queue: Arc<EngineQueue>,
    /// Request memory, charged for query replies retained until durable.
    memory: Arc<tokio::sync::Semaphore>,
    /// System commits acknowledged so far.
    system: u64,
    failure: Option<Error>,
    /// Admitted mutations plus staged writes, results and replaced values may hold this much.
    mutation_budget: usize,
    /// Mutations are refused while the log lags behind object storage.
    replication: Option<chunk_store::ReplicationProgress>,
}

impl Actor {
    pub fn new(
        store: Box<dyn Storage>,
        events: mpsc::Sender<Event>,
        effects: crate::ActionEffects,
        budgets: crate::Budgets,
        (readers, writers): (usize, usize),
        queue: Arc<EngineQueue>,
        memory: Arc<tokio::sync::Semaphore>,
    ) -> Result<Self> {
        let replication = store.replication();
        let (committer, initial) = Committer::new(store, events.clone(), budgets.system)?;
        let crate::commit::Initial { snapshot, deployments, jobs: scheduled, stored, retiring } = initial;
        let work = readiness::Work::new(stored);
        let mut engine = Engine::new()?;
        // Retained deployments compiled when they were deployed, so a remote runner loads them on first use.
        // Each worker and live action runs one call at a time, and so does this thread.
        let instances = readers + writers + actions::limit(&effects.executor, &budgets) + 1;
        let mut loader = crate::engine::Loader::new(&effects.executor, instances)?;
        let mut versions = BTreeMap::new();
        let mut installed = Vec::new();
        let mut unready = BTreeSet::new();
        let mut sources = BTreeMap::new();
        for deployment in deployments {
            deployment.validate().map_err(Error::Invalid)?;
            let id = DeploymentId::new(&deployment.id)?;
            if !Self::schema_ready(&deployment, &snapshot, &work)? {
                unready.insert(id.clone());
            }
            let env = effects.env(&deployment);
            let code = loader.load(&deployment.module, false)?;
            engine.register(id.clone(), &code, Limits::default(), env.clone())?;
            let secrets = effects.secrets.clone();
            let source = workers::Source { code, limits: Limits::default(), env, secrets };
            sources.insert(id.clone(), Arc::new(source));
            installed.push(id.clone());
            versions.insert(id, Some(Arc::new(deployment)));
        }
        let mut retired = BTreeSet::new();
        for id in &retiring {
            retired.insert(DeploymentId::new(id)?);
        }
        let readers = workers::Workers::new("chunk-read", readers, &events)?;
        let writers = workers::Workers::new("chunk-write", writers, &events)?;
        Ok(Self {
            scheduled: jobs::Scheduled::new(scheduled),
            timer: tokio::runtime::Builder::new_current_thread().enable_time().build()?,
            actions: actions::Actions::new(events, uuid::Uuid::new_v4().to_string(), effects, &budgets),
            recovering: false,
            watches: watches::Watches::new(snapshot.revision, &budgets),
            engine,
            loader,
            readers,
            writers,
            sources,
            reads: VecDeque::new(),
            rerun_turn: false,
            epoch: 0,
            versions,
            installed,
            retired,
            unready,
            work,
            deploying: None,
            releasing: None,
            view: Arc::new(View::new(snapshot)),
            catalogs: BTreeMap::new(),
            committer,
            outstanding: 0,
            mutations: BTreeMap::new(),
            occ: occ::Occ::new(budgets.history),
            pending: VecDeque::new(),
            pending_bytes: 0,
            deferred: VecDeque::new(),
            queue,
            memory,
            system: 0,
            failure: None,
            mutation_budget: budgets.mutations,
            replication,
        })
    }

    pub fn run(mut self, mut incoming: mpsc::Receiver<Event>, stopped: &AtomicBool) {
        self.dispatch_work();
        loop {
            if stopped.load(Ordering::Acquire) && self.outstanding == 0 {
                break;
            }
            let event = if let Some(wait) = self.scheduled.next_due() {
                self.timer
                    .block_on(async { tokio::time::timeout(wait, incoming.recv()).await })
                    .unwrap_or(Some(Event::Wake))
            } else {
                incoming.blocking_recv()
            };
            let Some(event) = event else {
                break;
            };
            self.handle(event, stopped.load(Ordering::Acquire));
        }
        incoming.close();
        while let Ok(event) = incoming.try_recv() {
            if let Event::Request { command, admitted } = event {
                self.queue.dequeued(admitted);
                command.reject(Error::Closed);
            }
        }
        self.fail(&Error::Closed);
        // Close the reply path before joining the committer, including early shutdown.
        drop(incoming);
    }

    /// Handles one event, then starts the work it made possible.
    fn handle(&mut self, event: Event, stopped: bool) {
        match event {
            Event::Scheduled { command, result } => {
                self.outstanding -= 1;
                self.scheduled(command, result);
                self.recovering &= self.outstanding != 0;
            }
            Event::ActionPlatform { id, sequence, request, reply } => {
                if stopped || self.failure.is_some() {
                    reply.finish(Err(Error::Closed));
                } else {
                    self.action_platform(&id, sequence, &request, reply);
                }
            }
            Event::ActionFinished { id, result } => self.finish_action(&id, result),
            Event::ActionTransaction { id, sequence, mode, function, arguments, reply } => {
                if stopped || self.failure.is_some() {
                    reply.finish(Err(Error::Closed));
                } else {
                    self.action_transaction(&id, sequence, mode, function, arguments, reply);
                }
            }
            Event::Request { command, admitted } => {
                self.queue.dequeued(admitted);
                if stopped {
                    command.reject(Error::Closed);
                } else if let Some(error) = &self.failure {
                    command.reject(error.clone());
                } else {
                    self.request(*command);
                }
            }
            Event::Prepared { operation, result } => {
                self.outstanding -= 1;
                self.prepared(&operation, result);
            }
            Event::Committed { operation, result } => {
                self.outstanding -= 1;
                self.committed(&operation, result);
            }
            Event::Installed { result } => {
                self.outstanding -= 1;
                self.installed(result);
            }
            Event::Worked { id, result } => self.worked(id, result),
            Event::Released { result } => {
                self.outstanding -= 1;
                self.released(result);
            }
            Event::BackfillRead { id, batch } => self.backfill_read(id, batch),
            Event::Computed(computed) => self.computed(*computed),
            Event::Evaluated(evaluated) => self.evaluated(*evaluated),
            Event::System { count, revision, snapshot } => self.system_committed(count, revision, snapshot),
            Event::Failed => {
                if self.failure.is_none() {
                    self.fail(&Error::CommitFailed);
                }
            }
            Event::Wake => {}
        }
        if !stopped {
            self.dispatch_actions();
            self.dispatch_jobs();
            self.dispatch_work();
            self.dispatch_mutations();
        }
        self.dispatch();
    }

    fn request(&mut self, command: Command) {
        match command {
            Command::Catalog { id, scope, caller, reply } => {
                let result = self.command_catalog(&id, &scope, &caller, &reply.cancellation);
                reply.finish(result);
            }
            Command::Suggest { id, request, caller, reply } => {
                let result = self.command_suggest(&id, request, &caller, &reply.cancellation);
                reply.finish(result);
            }
            Command::DomainManifest { id, reply } => reply.finish(self.check_deployment(&id).and_then(|()| {
                self.versions
                    .get(&id)
                    .and_then(Option::as_ref)
                    .map(|deployment| deployment.contracts.domains.clone())
                    .ok_or(Error::Contract)
            })),
            Command::Functions { id, reply } => reply.finish(self.check_deployment(&id).map(|()| {
                let deployment = self.versions.get(&id).and_then(Option::as_ref);
                deployment
                    .iter()
                    .flat_map(|deployment| &deployment.functions)
                    .filter(|(_, function)| function.visibility == Visibility::Public)
                    .map(|(name, function)| (name.clone(), function.kind))
                    .collect()
            })),
            Command::Contract { id, reply } => reply.finish(
                self.check_deployment(&id)
                    .and_then(|()| self.versions.get(&id).and_then(Option::clone).ok_or(Error::Unknown)),
            ),
            Command::PrepareAction { reply } => reply.finish(self.actions.prepare()),
            Command::ActionIdentity { id, reply } => reply.finish(self.actions.identity(&id)),
            Command::OwnedIdentity { id, owner, request, reply } => {
                reply.finish(self.actions.command_identity(&id, &owner, request));
            }
            Command::StartAction { purpose, id, call, reply } => {
                self.start_action(id, call, purpose, reply);
            }
            Command::JobStatus { id, caller, reply } => reply.finish(self.scheduled.get(&id, &caller)),
            Command::WakeHandoff { reply } => reply.finish(Ok(self.scheduled.snapshot.wake.clone())),
            Command::JobControl { command, reply } => self.job_control(command, reply),
            Command::Install { deployment, reply } => {
                if reply.cancellation.is_cancelled() {
                    reply.finish(Err(Error::Cancelled));
                    return;
                }
                let result = self.start_install(&deployment);
                match result {
                    Ok(true) => {
                        self.deploying = Some((deployment, reply));
                    }
                    Ok(false) => reply.finish(Ok(())),
                    Err(error) => reply.finish(Err(error)),
                }
            }
            #[cfg(test)]
            Command::Register { id, module, limits, reply } => self.register(id, &module, limits, reply),
            Command::Ready { id, reply } => self.await_ready(id, reply),
            Command::Readiness { id, reply } => reply.finish(self.readiness(&id)),
            Command::Release { id, reply } => self.start_release(id, reply),
            Command::CheckDeployment { id, reply } => reply.finish(self.check_deployment(&id)),
            Command::Deployments { reply } => reply.finish(Ok(self.installed.clone())),
            #[cfg(test)]
            Command::Staged { reply } => reply.finish(Ok(self.pending.len())),
            Command::Query { mut call, reply } => match self.normalize_scoped_call(&mut call, false) {
                Ok(()) => self.query(call, reply),
                Err(error) => reply.finish(Err(error)),
            },
            Command::Mutate { operation, mut call, reply } => {
                reply.queued.stop(Phase::Queue);
                match self.normalize_scoped_call(&mut call, false) {
                    Ok(()) => self.mutate(operation, call, reply),
                    Err(error) => reply.finish(Err(error)),
                }
            }
            Command::Subscribe { mut calls, reply } => {
                match calls.iter_mut().try_for_each(|call| self.normalize_scoped_call(call, false)) {
                    Ok(()) => self.subscribe(calls, reply),
                    Err(error) => reply.finish(Err(error)),
                }
            }
        }
    }

    #[cfg(test)]
    fn register(&mut self, id: DeploymentId, module: &[u8], limits: Limits, reply: Request<()>) {
        let result = if reply.cancellation.is_cancelled() {
            Err(Error::Cancelled)
        } else if self.versions.len() >= MAX_DEPLOYMENTS {
            Err(Error::Busy)
        } else {
            let env = crate::engine::Json::empty();
            self.loader.load(module, true).and_then(|code| {
                self.engine.register(id.clone(), &code, limits, env.clone())?;
                self.sources.insert(
                    id.clone(),
                    Arc::new(workers::Source { code, limits, env, secrets: self.actions.effects.secrets.clone() }),
                );
                self.installed.push(id.clone());
                self.versions.insert(id, None);
                Ok(())
            })
        };
        reply.finish(result);
    }

    fn check_deployment(&self, id: &DeploymentId) -> Result<()> {
        if self.retired.contains(id) {
            return Err(Error::Retired);
        }
        if self.releasing.as_ref().is_some_and(|(releasing, _)| releasing == id) {
            return Err(Error::Busy);
        }
        if self.unready.contains(id) {
            return Err(Error::NotReady);
        }
        self.versions.get(id).ok_or(Error::Unknown).map(|_| ())
    }

    fn normalize_scoped_call(&self, call: &mut Call, internal: bool) -> Result<()> {
        self.check_deployment(&call.deployment)?;
        if let Some(Some(deployment)) = self.versions.get(&call.deployment) {
            let function = deployment.functions.get(&call.function).ok_or(Error::Unknown)?;
            if !internal && function.visibility != Visibility::Public {
                return Err(Error::Unknown);
            }
            let mut arguments = serde_json::from_str(call.arguments.as_str())?;
            function.arguments.normalize_api(&mut arguments);
            if !function.arguments.accepts(&arguments) {
                return Err(Error::Contract);
            }
            call.arguments = arguments.into();
        }
        Ok(())
    }

    fn resolve(&self, call: &Call, mode: Mode) -> Result<Option<Function>> {
        if self.retired.contains(&call.deployment) {
            return Err(Error::Retired);
        }
        if self.releasing.as_ref().is_some_and(|(id, _)| id == &call.deployment) {
            return Err(Error::Busy);
        }
        let version = self.versions.get(&call.deployment).ok_or(Error::Unknown)?;
        let Some(deployment) = version else {
            return Ok(None);
        };
        let function = deployment.functions.get(&call.function).ok_or(Error::Unknown)?;
        let kind = match mode {
            Mode::Query => FunctionKind::Query,
            Mode::Mutation => FunctionKind::Mutation,
        };
        if function.kind != kind {
            return Err(Error::Contract);
        }
        Ok(Some(function.clone()))
    }

    /// Runs a query on this thread's engine.
    fn evaluate(&mut self, call: &Call, view: Arc<View>, cancellation: &Cancellation) -> Result<Execution> {
        let function = self.resolve(call, Mode::Query)?;
        let contract = self.versions.get(&call.deployment).cloned().flatten();
        let target = Target { call, function: function.as_ref(), contract, secrets: &self.actions.effects.secrets };
        evaluate(&mut self.engine, target, Mode::Query, view, cancellation, None).0
    }

    pub fn activity(&self) -> chunk_service::Activity {
        self.actions.activity.clone()
    }

    /// The resident deployments whose retirement is durable but not yet complete.
    pub fn retiring(&self) -> Vec<DeploymentId> {
        self.retired.iter().cloned().collect()
    }

    pub fn lane(&self) -> Arc<crate::system::Lane> {
        self.committer.lane()
    }

    fn send(&mut self, job: Job) -> Result<()> {
        self.committer.send(job)?;
        self.outstanding += 1;
        Ok(())
    }

    /// Bytes retained by staged writes, held results and the reads of conflicted mutations.
    fn pending_memory(&self) -> usize {
        self.pending_bytes
            + self.occ.retained()
            + self
                .mutations
                .values()
                .filter_map(|mutation| mutation.contended.as_ref())
                .map(occ::Retained::bytes)
                .sum::<usize>()
    }

    fn reset_pending(&mut self, error: &Error) {
        for (_, mutation) in std::mem::take(&mut self.mutations) {
            mutation.fail(error);
        }
        self.occ.clear();
        for (_, reply) in self.deferred.drain(..) {
            reply.finish(Err(error.clone()));
        }
        self.pending.clear();
        self.pending_bytes = 0;
        self.epoch += 1;
        self.view = Arc::new(View::new(self.view.base.clone()));
    }

    fn fail(&mut self, error: &Error) {
        self.actions.cancel();
        self.actions.refuse_waiting(error);
        self.failure = Some(error.clone());
        self.reset_pending(error);
        for waiting in self.reads.drain(..) {
            waiting.fail(error);
        }
        self.watches.fail(error);
        self.work.finish(|_, _| Some(Err(error.clone())));
    }
}
