//! A core's link to a function runner: one stream that every invocation shares, reopened once it breaks.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Cancel, Event, Load, Outcome, attach_request, attach_response, event::Kind,
    runner_client::RunnerClient,
};
use tokio::sync::{mpsc, oneshot};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::{
    Streaming,
    metadata::{Ascii, MetadataValue},
    transport::Endpoint,
};

/// The most events other than calls one invocation sends: its start, its first clock read and the outputs its log
/// budget keeps, with room to spare.
const NOTICES: u32 = 64;
/// The largest message a core sends: a module and its envelope.
const REQUEST_BYTES: usize = chunk_contract::MODULE_BYTES + (64 << 10);
/// The largest message a runner sends: a host request or an output, and its envelope.
const RESPONSE_BYTES: usize = chunk_contract::MODULE_MESSAGE_BYTES + (64 << 10);
const KEEPALIVE: Duration = Duration::from_secs(10);

/// The stream broke, or never opened, and its invocations must run again on another.
#[derive(Debug)]
pub(crate) struct Lost;

pub(crate) enum Incoming {
    Event(Event),
    Outcome(Outcome),
}

/// The runner at one endpoint, and the I/O threads its streams run on.
pub(crate) struct Client {
    endpoint: Endpoint,
    credential: MetadataValue<Ascii>,
    runtime: Option<tokio::runtime::Runtime>,
    current: tokio::sync::Mutex<Option<Arc<Connection>>>,
}

impl Client {
    pub fn new(endpoint: &str, credential: &str) -> std::io::Result<Self> {
        let endpoint = Endpoint::from_shared(endpoint.to_owned())
            .map_err(std::io::Error::other)?
            .connect_timeout(Duration::from_secs(5))
            .tcp_nodelay(true)
            .http2_keep_alive_interval(KEEPALIVE)
            .keep_alive_timeout(KEEPALIVE)
            .keep_alive_while_idle(true);
        let credential = format!("Bearer {credential}").parse().map_err(std::io::Error::other)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("chunk-runner-io")
            .enable_all()
            .build()?;
        Ok(Self { endpoint, credential, runtime: Some(runtime), current: tokio::sync::Mutex::default() })
    }

    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.as_ref().expect("runtime lives until drop")
    }

    /// Runs `future` to completion on the client's threads. Call it outside any async context.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime().block_on(future)
    }

    /// The open stream, or a new one.
    pub async fn connection(&self) -> Result<Arc<Connection>, String> {
        let mut current = self.current.lock().await;
        if let Some(connection) = current.as_ref().filter(|connection| !connection.closed()) {
            return Ok(connection.clone());
        }
        let opening = attach(self.endpoint.clone(), self.credential.clone());
        let connection = self.runtime().spawn(opening).await.map_err(|error| error.to_string())??;
        *current = Some(connection.clone());
        Ok(connection)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // The last module may drop on an executor, where a runtime can't block to shut down.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

async fn attach(endpoint: Endpoint, credential: MetadataValue<Ascii>) -> Result<Arc<Connection>, String> {
    let channel = endpoint.connect().await.map_err(|error| format!("cannot reach the function runner: {error}"))?;
    let mut client =
        RunnerClient::new(channel).max_decoding_message_size(RESPONSE_BYTES).max_encoding_message_size(REQUEST_BYTES);
    let (outgoing, requests) = mpsc::unbounded_channel();
    let mut request = tonic::Request::new(UnboundedReceiverStream::new(requests));
    request.metadata_mut().insert("authorization", credential);
    let responses = client.attach(request).await.map_err(|status| format!("function runner refused: {status}"))?;
    let connection =
        Arc::new(Connection { outgoing: Mutex::new(Some(outgoing)), state: Mutex::default(), next: AtomicU64::new(1) });
    tokio::spawn(read(connection.clone(), responses.into_inner()));
    Ok(connection)
}

/// Routes the runner's messages to the invocations and loads waiting for them, until the stream ends or the runner
/// breaks the protocol.
async fn read(connection: Arc<Connection>, mut responses: Streaming<AttachResponse>) {
    while let Ok(Some(AttachResponse { message: Some(message) })) = responses.message().await {
        let delivered = match message {
            attach_response::Message::Event(event) => connection.route(event.invocation, |route| {
                if !matches!(event.kind, Some(Kind::Call(_))) {
                    route.notices += 1;
                }
                (route.notices <= NOTICES).then_some(Incoming::Event(event))
            }),
            attach_response::Message::Outcome(outcome) => connection.finish(outcome),
            attach_response::Message::Loaded(loaded) => {
                let result = if loaded.error.is_empty() { Ok(()) } else { Err(loaded.error) };
                for waiter in connection.state().loads.remove(loaded.module.as_slice()).unwrap_or_default() {
                    let _ = waiter.send(result.clone());
                }
                true
            }
        };
        if !delivered {
            tracing::warn!("function runner broke the protocol; reconnecting");
            break;
        }
    }
    connection.close();
}

struct Route {
    incoming: mpsc::UnboundedSender<Incoming>,
    notices: u32,
}

#[derive(Default)]
struct State {
    closed: bool,
    routes: HashMap<u64, Route>,
    loads: HashMap<Vec<u8>, Vec<oneshot::Sender<Result<(), String>>>>,
}

/// One open stream to the runner.
pub(crate) struct Connection {
    outgoing: Mutex<Option<mpsc::UnboundedSender<AttachRequest>>>,
    state: Mutex<State>,
    next: AtomicU64,
}

impl Connection {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn closed(&self) -> bool {
        self.state().closed
    }

    fn close(&self) {
        self.outgoing.lock().unwrap_or_else(PoisonError::into_inner).take();
        let mut state = self.state();
        state.closed = true;
        state.routes.clear();
        state.loads.clear();
    }

    /// Hands invocation `id` what `message` makes of its route, returning false if it makes nothing. A message for
    /// an invocation that ended or was cancelled is dropped.
    fn route(&self, id: u64, message: impl FnOnce(&mut Route) -> Option<Incoming>) -> bool {
        let mut state = self.state();
        let Some(route) = state.routes.get_mut(&id) else { return true };
        let Some(message) = message(route) else { return false };
        let _ = route.incoming.send(message);
        true
    }

    fn finish(&self, outcome: Outcome) -> bool {
        let route = self.state().routes.remove(&outcome.invocation);
        if let Some(route) = route {
            let _ = route.incoming.send(Incoming::Outcome(outcome));
        }
        true
    }

    pub fn send(&self, message: attach_request::Message) -> Result<(), Lost> {
        let outgoing = self.outgoing.lock().unwrap_or_else(PoisonError::into_inner);
        let outgoing = outgoing.as_ref().ok_or(Lost)?;
        outgoing.send(AttachRequest { message: Some(message) }).map_err(|_| Lost)
    }

    /// Starts routing a new invocation's messages, returning its ID.
    pub fn open(&self) -> Result<(u64, mpsc::UnboundedReceiver<Incoming>), Lost> {
        let (incoming, receiver) = mpsc::unbounded_channel();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state();
        if state.closed {
            return Err(Lost);
        }
        state.routes.insert(id, Route { incoming, notices: 0 });
        Ok((id, receiver))
    }

    /// Stops routing invocation `id`, cancelling it on the runner unless it ended.
    pub fn forget(&self, id: u64) {
        if self.state().routes.remove(&id).is_some() {
            let _ = self.send(attach_request::Message::Cancel(Cancel { invocation: id }));
        }
    }

    /// Gives the runner module `hash`, waiting until it compiled it.
    pub async fn load(&self, hash: &[u8; 32], wasm: Bytes) -> Result<Result<(), String>, Lost> {
        let (loaded, receiver) = oneshot::channel();
        let first = {
            let mut state = self.state();
            if state.closed {
                return Err(Lost);
            }
            let waiters = state.loads.entry(hash.to_vec()).or_default();
            waiters.push(loaded);
            waiters.len() == 1
        };
        if first {
            self.send(attach_request::Message::Load(Load { module: hash.to_vec(), wasm }))?;
        }
        receiver.await.map_err(|_| Lost)
    }
}
