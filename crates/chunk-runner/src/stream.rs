//! One core's stream: the modules it loaded, and the invocations it runs, each in its own task.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Invoke, Load, Loaded, Reason, attach_request, attach_response, runner_server,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    task::AbortHandle,
};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use crate::{
    Config, invocation,
    modules::{Hash, Modules},
    outgoing::{self, Outgoing, Responses},
    tenants::{Tenant, Tenants},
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
    pub instances: Arc<Semaphore>,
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
            .streams
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| Status::resource_exhausted("the environment has too many streams open"))?;
        let (outgoing, responses) = outgoing::channel(attached.clone());
        let (finished, done) = mpsc::unbounded_channel();
        let (compiled, loaded) = mpsc::unbounded_channel();
        let stream = Stream {
            tenant,
            _attached: attached,
            shared: self.shared.clone(),
            outgoing,
            invocations: HashMap::new(),
            invocation_bytes: 0,
            finished,
            proven: Proven::default(),
            loads: VecDeque::new(),
            compiling: None,
            compiled,
        };
        tokio::spawn(stream.run(request.into_inner(), done, loaded, self.stop.clone()));
        Ok(Response::new(responses))
    }
}

struct Running {
    replies: mpsc::Sender<chunk_proto::runner::v1::Reply>,
    task: AbortHandle,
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
    _attached: Arc<OwnedSemaphorePermit>,
    outgoing: Outgoing,
    invocations: HashMap<u64, Running>,
    invocation_bytes: usize,
    finished: mpsc::UnboundedSender<u64>,
    proven: Proven,
    loads: VecDeque<Pending>,
    /// The load being compiled. Closing the stream drops it if it still waits for its turn.
    compiling: Option<AbortHandle>,
    compiled: mpsc::UnboundedSender<(Hash, Result<(), String>)>,
}

/// A load waiting to compile, holding its bytes' share of its environment's budget.
struct Pending {
    load: Load,
    charge: OwnedSemaphorePermit,
}

impl Stream {
    async fn run(
        mut self,
        mut incoming: Streaming<AttachRequest>,
        mut finished: mpsc::UnboundedReceiver<u64>,
        mut compiled: mpsc::UnboundedReceiver<(Hash, Result<(), String>)>,
        stop: CancellationToken,
    ) {
        let outgoing = self.outgoing.clone();
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                () = outgoing.overflowed() => break,
                Some(invocation) = finished.recv() => self.forget(invocation),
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
        for running in self.invocations.values() {
            running.task.abort();
        }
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
            attach_request::Message::Load(load) => {
                let charge = u32::try_from(load.wasm.len())
                    .ok()
                    .filter(|_| self.loads.len() < LOADS_PER_STREAM)
                    .and_then(|bytes| self.tenant.loads.clone().try_acquire_many_owned(bytes).ok());
                let Some(charge) = charge else {
                    self.loaded(load.module, Err("too many modules loading at once; load it again later".into()));
                    return Ok(());
                };
                self.loads.push_back(Pending { load, charge });
                self.compile_next();
            }
            attach_request::Message::Cancel(cancel) => {
                if let Some(running) = self.invocations.get(&cancel.invocation) {
                    running.task.abort();
                }
                self.forget(cancel.invocation);
            }
        }
        Ok(())
    }

    fn invoke(&mut self, invoke: Invoke) -> Result<(), Status> {
        let id = invoke.invocation;
        if self.invocations.contains_key(&id) {
            return Err(Status::invalid_argument("invocation ID in use"));
        }
        let bytes = invoke.function.len() + invoke.arguments.len();
        if bytes > chunk_contract::MODULE_MESSAGE_BYTES {
            self.outgoing.send(invocation::refused(id, Reason::MessageTooLarge, ""));
            return Ok(());
        }
        if self.invocations.len() >= self.shared.config.invocations_per_stream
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
            tenant: self.tenant.slots.clone(),
            instances: self.shared.instances.clone(),
            outgoing: self.outgoing.clone(),
            replies: receiver,
        };
        let finished = self.finished.clone();
        let task = tokio::spawn(async move {
            invocation::run(invoke, context).await;
            let _ = finished.send(id);
        });
        self.invocations.insert(id, Running { replies, task: task.abort_handle(), bytes });
        self.invocation_bytes += bytes;
        Ok(())
    }

    fn forget(&mut self, invocation: u64) {
        if let Some(running) = self.invocations.remove(&invocation) {
            self.invocation_bytes -= running.bytes;
        }
    }

    /// Starts compiling the oldest waiting load, unless one is compiling.
    fn compile_next(&mut self) {
        if self.compiling.is_some() {
            return;
        }
        let Some(Pending { load: Load { module, wasm }, charge }) = self.loads.pop_front() else { return };
        let Ok(hash) = <Hash>::try_from(module.as_slice()) else {
            self.loaded(module, Err("a module is named by its SHA-256".into()));
            return self.compile_next();
        };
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
