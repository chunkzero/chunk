use std::{
    collections::BTreeSet,
    sync::{Arc, mpsc},
    thread::JoinHandle,
};

use crate::engine::{Cancellation, DeploymentId, Execution, Limits, Mode};
use chunk_contract::{Deployment, Function};

use super::watches::Job;
use crate::{
    Result,
    engine::{Code, Engine},
    evaluate::{Target, evaluate},
    reads::{Change, Dependencies, View},
    service::{Call, Event, Request, Update},
    timing::{Phase, Timer},
};

/// Code that workers load on first use.
pub(crate) struct Source {
    pub code: Code,
    pub limits: Limits,
    /// What `ctx.env` reads.
    pub env: crate::engine::Json,
    /// Redacts what queries log.
    pub secrets: crate::effects::SecretSlot,
}

pub(crate) enum Ticket {
    /// `overlay` holds the staged writes the view included, to pick the reply's revision.
    Query {
        reply: Request<Update>,
        epoch: u64,
        overlay: Vec<Arc<[Change]>>,
    },
    Watch(Job),
    /// One execution of a mutation, against the view after `snapshot` staged app commits.
    Mutation {
        operation: String,
        execution: u64,
        snapshot: u64,
        timestamp: i64,
        seed: u64,
    },
}

/// One call handed to a worker and back. It carries everything the execution needs and shares nothing mutable with
/// the engine thread.
pub(crate) struct Task {
    pub ticket: Ticket,
    pub call: Call,
    pub function: Option<Function>,
    pub contract: Option<Arc<Deployment>>,
    pub source: Arc<Source>,
    pub view: Arc<View>,
    pub cancellation: Cancellation,
}

pub(crate) struct Evaluated {
    pub worker: usize,
    pub task: Task,
    pub result: Result<Execution>,
    pub reads: Dependencies,
}

/// A backfill batch for a worker to transform with `to` in the bundle of a resident deployment.
pub(crate) struct Compute {
    pub id: u64,
    pub batch: chunk_store::Backfill,
    pub deployment: DeploymentId,
    pub source: Arc<Source>,
}

pub(crate) struct Computed {
    pub worker: usize,
    pub id: u64,
    pub result: Result<(chunk_store::Backfill, Vec<serde_json::Value>)>,
}

enum Work {
    Task(Box<Task>),
    Compute(Box<Compute>, Cancellation),
    Release(DeploymentId),
}

struct Worker {
    jobs: Option<mpsc::Sender<Work>>,
    thread: Option<JoinHandle<()>>,
    /// Deployment of the task in progress.
    busy: Option<DeploymentId>,
}

/// A pool of engines, each running one task at a time; the engine thread queues the rest.
pub(super) struct Workers {
    workers: Vec<Worker>,
    stop: Cancellation,
}

impl Workers {
    /// Starts `count` workers whose threads are named `<name>-<index>`.
    pub fn new(name: &str, count: usize, events: &tokio::sync::mpsc::Sender<Event>) -> Result<Self> {
        let workers = (0..count)
            .map(|index| {
                let (jobs, incoming) = mpsc::channel();
                let events = events.clone();
                let thread = std::thread::Builder::new()
                    .name(format!("{name}-{index}"))
                    .spawn(move || work(index, &incoming, &events))?;
                Ok(Worker { jobs: Some(jobs), thread: Some(thread), busy: None })
            })
            .collect::<Result<_>>()?;
        Ok(Self { workers, stop: Cancellation::default() })
    }

    pub fn count(&self) -> usize {
        self.workers.len()
    }

    /// Cancels the pool's running tasks when the backend stops.
    pub fn stopping(&self) -> Cancellation {
        self.stop.clone()
    }

    pub fn alive(&self) -> bool {
        self.workers.iter().any(|worker| worker.jobs.is_some())
    }

    pub fn idle(&self) -> bool {
        self.workers.iter().any(|worker| worker.busy.is_none() && worker.jobs.is_some())
    }

    /// How many workers are running a task.
    pub fn busy(&self) -> usize {
        self.workers.iter().filter(|worker| worker.busy.is_some()).count()
    }

    pub fn references(&self, deployment: &DeploymentId) -> bool {
        self.workers.iter().any(|worker| worker.busy.as_ref() == Some(deployment))
    }

    /// Hands the task to an idle worker, or returns it if none can take it.
    pub fn send(&mut self, task: Task) -> std::result::Result<(), Box<Task>> {
        let deployment = task.call.deployment.clone();
        match self.hand(deployment, Work::Task(Box::new(task))) {
            Ok(()) => Ok(()),
            Err(Work::Task(task)) => Err(task),
            Err(_) => unreachable!("sent a task"),
        }
    }

    /// Hands the batch to an idle worker, or returns it if none can take it.
    pub fn send_compute(&mut self, compute: Compute) -> std::result::Result<(), Box<Compute>> {
        let deployment = compute.deployment.clone();
        match self.hand(deployment, Work::Compute(Box::new(compute), self.stop.clone())) {
            Ok(()) => Ok(()),
            Err(Work::Compute(compute, _)) => Err(compute),
            Err(_) => unreachable!("sent a batch"),
        }
    }

    fn hand(&mut self, deployment: DeploymentId, work: Work) -> std::result::Result<(), Work> {
        let Some(worker) = self.workers.iter_mut().find(|worker| worker.busy.is_none() && worker.jobs.is_some()) else {
            return Err(work);
        };
        let jobs = worker.jobs.as_ref().expect("live worker");
        match jobs.send(work) {
            Ok(()) => {
                worker.busy = Some(deployment);
                Ok(())
            }
            Err(mpsc::SendError(work)) => {
                worker.jobs = None;
                Err(work)
            }
        }
    }

    pub fn done(&mut self, worker: usize) {
        self.workers[worker].busy = None;
    }

    pub fn release(&self, deployment: &DeploymentId) {
        for worker in &self.workers {
            if let Some(jobs) = &worker.jobs {
                let _ = jobs.send(Work::Release(deployment.clone()));
            }
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.cancel();
        for worker in &mut self.workers {
            worker.jobs.take();
        }
        for worker in &mut self.workers {
            if let Some(thread) = worker.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

fn work(index: usize, incoming: &mpsc::Receiver<Work>, events: &tokio::sync::mpsc::Sender<Event>) {
    let mut engine = Engine::new();
    let mut loaded = BTreeSet::new();
    while let Ok(work) = incoming.recv() {
        let task = match work {
            Work::Release(deployment) => {
                if loaded.remove(&deployment)
                    && let Ok(engine) = &mut engine
                {
                    engine.release(&deployment);
                }
                continue;
            }
            Work::Compute(compute, stop) => {
                let Compute { id, batch, deployment, source } = *compute;
                let result = match &mut engine {
                    Ok(engine) => load(engine, &mut loaded, &deployment, &source)
                        .and_then(|()| crate::migrations::backfill(engine, &deployment, batch, &stop)),
                    Err(error) => Err(error.clone()),
                };
                let computed = Computed { worker: index, id, result };
                if events.blocking_send(Event::Computed(Box::new(computed))).is_err() {
                    break;
                }
                continue;
            }
            Work::Task(task) => *task,
        };
        let (result, reads) = match &mut engine {
            Ok(engine) => run(engine, &mut loaded, &task),
            Err(error) => (Err(error.clone()), Dependencies::default()),
        };
        let evaluated = Evaluated { worker: index, task, result, reads };
        if events.blocking_send(Event::Evaluated(Box::new(evaluated))).is_err() {
            break;
        }
    }
}

fn run(engine: &mut Engine, loaded: &mut BTreeSet<DeploymentId>, task: &Task) -> (Result<Execution>, Dependencies) {
    if let Err(error) = load(engine, loaded, &task.call.deployment, &task.source) {
        return (Err(error), Dependencies::default());
    }
    let timer = Timer::start();
    let target = Target {
        call: &task.call,
        function: task.function.as_ref(),
        contract: task.contract.clone(),
        secrets: &task.source.secrets,
    };
    let (mode, context, phase) = match &task.ticket {
        Ticket::Query { .. } => (Mode::Query, None, Phase::Query),
        Ticket::Watch(_) => (Mode::Query, None, Phase::Reevaluate),
        Ticket::Mutation { operation, timestamp, seed, .. } => {
            (Mode::Mutation, Some((*timestamp, *seed, operation.clone())), Phase::Mutation)
        }
    };
    let evaluated = evaluate(engine, target, mode, task.view.clone(), &task.cancellation, context);
    timer.stop(phase);
    evaluated
}

fn load(
    engine: &mut Engine,
    loaded: &mut BTreeSet<DeploymentId>,
    deployment: &DeploymentId,
    source: &Source,
) -> Result<()> {
    if !loaded.contains(deployment) {
        engine.register(deployment.clone(), &source.code, source.limits, source.env.clone())?;
        loaded.insert(deployment.clone());
    }
    Ok(())
}
