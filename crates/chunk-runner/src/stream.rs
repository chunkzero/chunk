//! One core's stream: the modules it loaded, and the invocations it runs, each in its own task.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Invoke, Load, Loaded, Reason, attach_request, attach_response, runner_server,
};
use tokio::{
    sync::{Semaphore, mpsc},
    task::AbortHandle,
};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use crate::{
    Config,
    invocation::{self, Outgoing},
    modules::{Hash, Modules},
    tenants::Tenants,
};

/// The most modules a stream may invoke at once; loading another forgets its oldest.
const MODULES_PER_STREAM: usize = 64;
/// The most loads a stream may have waiting to compile.
const LOADS_PER_STREAM: usize = 16;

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
    type AttachStream = UnboundedReceiverStream<Result<AttachResponse, Status>>;

    async fn attach(&self, request: Request<Streaming<AttachRequest>>) -> Result<Response<Self::AttachStream>, Status> {
        let environment = crate::auth::authenticate(&self.shared.config.key, &request)?;
        let (outgoing, responses) = mpsc::unbounded_channel();
        let (finished, done) = mpsc::unbounded_channel();
        let (compiled, loaded) = mpsc::unbounded_channel();
        let stream = Stream {
            tenant: self.shared.tenants.slots(&environment),
            shared: self.shared.clone(),
            outgoing,
            invocations: HashMap::new(),
            finished,
            proven: Proven::default(),
            loads: VecDeque::new(),
            compiling: false,
            compiled,
        };
        tokio::spawn(stream.run(request.into_inner(), done, loaded, self.stop.clone()));
        Ok(Response::new(UnboundedReceiverStream::new(responses)))
    }
}

struct Running {
    replies: mpsc::Sender<chunk_proto::runner::v1::Reply>,
    task: AbortHandle,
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
    tenant: Arc<Semaphore>,
    outgoing: Outgoing,
    invocations: HashMap<u64, Running>,
    finished: mpsc::UnboundedSender<u64>,
    proven: Proven,
    loads: VecDeque<Load>,
    compiling: bool,
    compiled: mpsc::UnboundedSender<(Hash, Result<(), String>)>,
}

impl Stream {
    async fn run(
        mut self,
        mut incoming: Streaming<AttachRequest>,
        mut finished: mpsc::UnboundedReceiver<u64>,
        mut compiled: mpsc::UnboundedReceiver<(Hash, Result<(), String>)>,
        stop: CancellationToken,
    ) {
        loop {
            tokio::select! {
                () = stop.cancelled() => break,
                Some(invocation) = finished.recv() => {
                    self.invocations.remove(&invocation);
                }
                Some((hash, result)) = compiled.recv() => self.compiled(hash, result),
                message = incoming.message() => match message {
                    Ok(Some(AttachRequest { message: Some(message) })) => {
                        if let Err(status) = self.handle(message) {
                            let _ = self.outgoing.send(Err(status));
                            break;
                        }
                    }
                    Ok(Some(AttachRequest { message: None })) => {
                        let _ = self.outgoing.send(Err(Status::invalid_argument("empty message")));
                        break;
                    }
                    Ok(None) | Err(_) => break,
                },
            }
        }
        for running in self.invocations.values() {
            running.task.abort();
        }
    }

    fn handle(&mut self, message: attach_request::Message) -> Result<(), Status> {
        match message {
            attach_request::Message::Invoke(invoke) => return self.invoke(invoke),
            attach_request::Message::Reply(reply) => {
                let Some(running) = self.invocations.get(&reply.invocation) else { return Ok(()) };
                match running.replies.try_send(reply) {
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        return Err(Status::invalid_argument("a reply no call waits for"));
                    }
                    Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
                }
            }
            attach_request::Message::Load(load) => {
                if self.loads.len() >= LOADS_PER_STREAM {
                    return Err(Status::resource_exhausted("too many modules waiting to load"));
                }
                self.loads.push_back(load);
                self.compile_next();
            }
            attach_request::Message::Cancel(cancel) => {
                if let Some(running) = self.invocations.remove(&cancel.invocation) {
                    running.task.abort();
                }
            }
        }
        Ok(())
    }

    fn invoke(&mut self, invoke: Invoke) -> Result<(), Status> {
        let id = invoke.invocation;
        if self.invocations.contains_key(&id) {
            return Err(Status::invalid_argument("invocation ID in use"));
        }
        if self.invocations.len() >= self.shared.config.invocations_per_stream {
            let _ = self.outgoing.send(Ok(invocation::refused(id, Reason::Overloaded, "too many invocations")));
            return Ok(());
        }
        let module = <Hash>::try_from(invoke.module.as_slice())
            .ok()
            .filter(|hash| self.proven.set.contains(hash))
            .and_then(|hash| self.shared.modules.get(&hash));
        let Some(module) = module else {
            let _ = self.outgoing.send(Ok(invocation::refused(id, Reason::ModuleMissing, "load the module")));
            return Ok(());
        };
        let (replies, receiver) = mpsc::channel(1);
        let context = invocation::Context {
            module,
            tenant: self.tenant.clone(),
            instances: self.shared.instances.clone(),
            outgoing: self.outgoing.clone(),
            replies: receiver,
        };
        let finished = self.finished.clone();
        let task = tokio::spawn(async move {
            invocation::run(invoke, context).await;
            let _ = finished.send(id);
        });
        self.invocations.insert(id, Running { replies, task: task.abort_handle() });
        Ok(())
    }

    /// Starts compiling the oldest waiting load, unless one is compiling.
    fn compile_next(&mut self) {
        if self.compiling {
            return;
        }
        let Some(Load { module, wasm }) = self.loads.pop_front() else { return };
        let Ok(hash) = <Hash>::try_from(module.as_slice()) else {
            self.loaded(module, Err("a module is named by its SHA-256".into()));
            return self.compile_next();
        };
        self.compiling = true;
        let (modules, compiled) = (self.shared.modules.clone(), self.compiled.clone());
        tokio::spawn(async move {
            let result = modules.load(hash, wasm).await;
            let _ = compiled.send((hash, result));
        });
    }

    fn compiled(&mut self, hash: Hash, result: Result<(), String>) {
        self.compiling = false;
        if result.is_ok() {
            self.proven.insert(hash);
        }
        self.loaded(hash.to_vec(), result);
        self.compile_next();
    }

    fn loaded(&self, module: Vec<u8>, result: Result<(), String>) {
        let loaded = Loaded { module, error: result.err().unwrap_or_default() };
        let _ = self.outgoing.send(Ok(AttachResponse { message: Some(attach_response::Message::Loaded(loaded)) }));
    }
}
