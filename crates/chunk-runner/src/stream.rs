//! One core's stream: the modules it loaded, and the invocations it runs, each in its own task.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Class, Invoke, Load, Loaded, Outcome, Reason, attach_request, attach_response,
    runner_server,
};
use tokio::{
    sync::mpsc,
    task::{self, AbortHandle, JoinError, JoinSet},
};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use crate::{
    Config, connections, invocation,
    modules::{Hash, Modules},
    outgoing::{self, Outgoing, Responses},
    slots::Slots,
    tenants::{Charge, Tenant, Tenants},
};

/// The most modules a stream may invoke at once; loading another forgets its oldest.
const MODULES_PER_STREAM: usize = 64;
/// The most loads a stream may have waiting to compile. Their bytes are charged to the environment.
const LOADS_PER_STREAM: usize = 16;
/// The most bytes of function names and arguments a stream's invocations may hold while they wait or run.
const INVOCATION_BYTES_PER_STREAM: usize = 64 << 20;

pub(crate) struct Shared {
    pub config: Config,
    pub modules: Arc<Modules>,
    pub tenants: Tenants,
    pub slots: Arc<Slots>,
}

pub(crate) struct Service {
    pub shared: Arc<Shared>,
    /// Ends every stream.
    pub stop: CancellationToken,
}

#[tonic::async_trait]
impl runner_server::Runner for Service {
    type AttachStream = Responses;

    async fn attach(&self, request: Request<Streaming<AttachRequest>>) -> Result<Response<Self::AttachStream>, Status> {
        let environment = crate::auth::authenticate(&self.shared.config.key, &request)?;
        let tenant = self.shared.tenants.get(&environment);
        let attached = tenant
            .stream()
            .map(Arc::new)
            .ok_or_else(|| Status::resource_exhausted("the environment has too many streams open"))?;
        let connection = request.extensions().get::<connections::Link>().map(connections::Link::attach);
        let (outgoing, responses) = outgoing::channel(attached.clone(), connection);
        let (compiled, loaded) = mpsc::unbounded_channel();
        let stream = Stream {
            tenant,
            _attached: attached,
            shared: self.shared.clone(),
            outgoing,
            invocations: HashMap::new(),
            tasks: JoinSet::new(),
            charged: HashMap::new(),
            invocation_bytes: 0,
            last_invocation: None,
            proven: Proven::default(),
            loads: VecDeque::new(),
            compiling: None,
            compiled,
        };
        tokio::spawn(stream.run(request.into_inner(), loaded, self.stop.clone()));
        Ok(Response::new(responses))
    }
}

/// An invocation the core may still reply to or cancel.
struct Running {
    replies: mpsc::Sender<chunk_proto::runner::v1::Reply>,
    task: AbortHandle,
}

/// What an invocation's task holds until it ends: its ID and the bytes it charges the stream.
struct Charged {
    invocation: u64,
    bytes: usize,
}

/// The modules a stream loaded, oldest first.
#[derive(Default)]
struct Proven {
    order: VecDeque<Hash>,
    set: HashSet<Hash>,
}

impl Proven {
    fn insert(&mut self, hash: Hash) {
        if self.set.insert(hash) {
            self.order.push_back(hash);
        }
        while self.order.len() > MODULES_PER_STREAM {
            let oldest = self.order.pop_front().expect("a module");
            self.set.remove(&oldest);
        }
    }
}

struct Stream {
    shared: Arc<Shared>,
    tenant: Arc<Tenant>,
    /// Holds one of the environment's streams.
    _attached: Arc<Charge>,
    outgoing: Outgoing,
    /// The invocations by ID, each until it ends or is cancelled.
    invocations: HashMap<u64, Running>,
    /// Every invocation's task, cancelled ones included, until it ends. Each counts against the stream's limits until
    /// then, and closing the stream aborts them all. A task returns its outcome, which the stream sends once it has
    /// released the task's charges.
    tasks: JoinSet<Option<Outcome>>,
    charged: HashMap<task::Id, Charged>,
    invocation_bytes: usize,
    /// The highest invocation ID the core has used. Each invocation must use a higher one, so a cancelled invocation's
    /// late messages never name a live one.
    last_invocation: Option<u64>,
    proven: Proven,
    loads: VecDeque<Pending>,
    /// The load being compiled. Closing the stream drops it if it still waits for its turn.
    compiling: Option<AbortHandle>,
    compiled: mpsc::UnboundedSender<(Hash, Result<(), String>)>,
}

/// A load waiting to compile, holding its bytes' share of its environment's budget.
struct Pending {
    hash: Hash,
    wasm: bytes::Bytes,
    charge: Charge,
}

impl Stream {
    async fn run(
        mut self,
        mut incoming: Streaming<AttachRequest>,
        mut compiled: mpsc::UnboundedReceiver<(Hash, Result<(), String>)>,
        stop: CancellationToken,
    ) {
        let outgoing = self.outgoing.clone();
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                () = outgoing.overflowed() => break,
                Some(ended) = self.tasks.join_next_with_id() => self.ended(ended),
                Some((hash, result)) = compiled.recv() => self.compiled(hash, result),
                message = incoming.message() => match message {
                    Ok(Some(AttachRequest { message: Some(message) })) => {
                        if let Err(status) = self.handle(message) {
                            self.outgoing.end(status);
                            break;
                        }
                    }
                    Ok(Some(AttachRequest { message: None })) => {
                        self.outgoing.end(Status::invalid_argument("empty message"));
                        break;
                    }
                    Ok(None) | Err(_) => break,
                },
            }
        }
        self.tasks.abort_all();
        // A compile still waiting for its turn is dropped with its upload. One that started holds its charges until it
        // ends.
        if let Some(compiling) = &self.compiling {
            compiling.abort();
        }
        self.outgoing.finish();
    }

    fn handle(&mut self, message: attach_request::Message) -> Result<(), Status> {
        match message {
            attach_request::Message::Invoke(invoke) => return self.invoke(invoke),
            attach_request::Message::Reply(reply) => {
                if reply.body.len() > chunk_contract::MODULE_MESSAGE_BYTES {
                    return Err(Status::invalid_argument("reply exceeds size limit"));
                }
                let Some(running) = self.invocations.get(&reply.invocation) else { return Ok(()) };
                match running.replies.try_send(reply) {
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        return Err(Status::invalid_argument("a reply no call waits for"));
                    }
                    Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
            attach_request::Message::Load(Load { module, wasm }) => {
                let Ok(hash) = <Hash>::try_from(module.as_slice()) else {
                    self.loaded(module, Err("a module is named by its SHA-256".into()));
                    return Ok(());
                };
                if wasm.len() > chunk_contract::MODULE_BYTES {
                    self.loaded(module, Err("module exceeds size limit".into()));
                    return Ok(());
                }
                let charge = u32::try_from(wasm.len())
                    .ok()
                    .filter(|_| self.loads.len() < LOADS_PER_STREAM)
                    .and_then(|bytes| self.tenant.load(bytes));
                let Some(charge) = charge else {
                    self.loaded(module, Err("too many modules loading at once; load it again later".into()));
                    return Ok(());
                };
                self.loads.push_back(Pending { hash, wasm, charge });
                self.compile_next();
            }
            attach_request::Message::Cancel(cancel) => {
                // Its task keeps its charges until it ends.
                if let Some(running) = self.invocations.remove(&cancel.invocation) {
                    running.task.abort();
                }
            }
        }
        Ok(())
    }

    fn invoke(&mut self, invoke: Invoke) -> Result<(), Status> {
        let id = invoke.invocation;
        if self.last_invocation.is_some_and(|last| id <= last) {
            return Err(Status::invalid_argument("invocation IDs must increase"));
        }
        if invoke.class() == Class::Unspecified {
            return Err(Status::invalid_argument("an invocation names its class"));
        }
        self.last_invocation = Some(id);
        let bytes = invoke.function.len() + invoke.arguments.len();
        if bytes > chunk_contract::MODULE_MESSAGE_BYTES {
            self.outgoing.send(invocation::refused(id, Reason::MessageTooLarge, ""));
            return Ok(());
        }
        // Tasks that have already ended don't count against the limits.
        while let Some(ended) = self.tasks.try_join_next_with_id() {
            self.ended(ended);
        }
        if self.tasks.len() >= self.shared.config.invocations_per_stream
            || self.invocation_bytes + bytes > INVOCATION_BYTES_PER_STREAM
        {
            self.outgoing.send(invocation::refused(id, Reason::Overloaded, "too many invocations"));
            return Ok(());
        }
        let module = <Hash>::try_from(invoke.module.as_slice())
            .ok()
            .filter(|hash| self.proven.set.contains(hash))
            .and_then(|hash| self.shared.modules.get(&hash));
        let Some(module) = module else {
            self.outgoing.send(invocation::refused(id, Reason::ModuleMissing, "load the module"));
            return Ok(());
        };
        let (replies, receiver) = mpsc::channel(1);
        let context = invocation::Context {
            module,
            tenant: self.tenant.clone(),
            slots: self.shared.slots.clone(),
            outgoing: self.outgoing.clone(),
            replies: receiver,
        };
        let task = self.tasks.spawn(invocation::run(invoke, context));
        self.charged.insert(task.id(), Charged { invocation: id, bytes });
        self.invocations.insert(id, Running { replies, task });
        self.invocation_bytes += bytes;
        Ok(())
    }

    /// Releases an ended task's charges, then sends its outcome unless its invocation was cancelled. So the core
    /// never sees an outcome while the invocation still counts against the stream's limits.
    fn ended(&mut self, ended: Result<(task::Id, Option<Outcome>), JoinError>) {
        let (task, outcome) = ended.unwrap_or_else(|error| (error.id(), None));
        let Some(Charged { invocation, bytes }) = self.charged.remove(&task) else { return };
        self.invocation_bytes -= bytes;
        if self.invocations.remove(&invocation).is_some()
            && let Some(outcome) = outcome
        {
            self.outgoing.send(AttachResponse { message: Some(attach_response::Message::Outcome(outcome)) });
        }
    }

    /// Starts compiling the oldest waiting load, unless one is compiling.
    fn compile_next(&mut self) {
        if self.compiling.is_some() {
            return;
        }
        let Some(Pending { hash, wasm, charge }) = self.loads.pop_front() else { return };
        let (modules, compiled) = (self.shared.modules.clone(), self.compiled.clone());
        let task = tokio::spawn(async move {
            let result = modules.load(hash, wasm, charge).await;
            let _ = compiled.send((hash, result));
        });
        self.compiling = Some(task.abort_handle());
    }

    fn compiled(&mut self, hash: Hash, result: Result<(), String>) {
        self.compiling = None;
        if result.is_ok() {
            self.proven.insert(hash);
        }
        self.loaded(hash.to_vec(), result);
        self.compile_next();
    }

    fn loaded(&self, module: Vec<u8>, result: Result<(), String>) {
        let loaded = Loaded { module, error: result.err().unwrap_or_default() };
        self.outgoing.send(AttachResponse { message: Some(attach_response::Message::Loaded(loaded)) });
    }
}
