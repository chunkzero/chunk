//! A core's link to a function runner: one stream that every invocation shares, reopened once it breaks.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Cancel, Event, Load, Outcome, attach_request, attach_response, event::Kind,
    runner_client::RunnerClient,
};
use prost::Message;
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
/// The most bytes of one invocation's messages that may wait unread: a call or an outcome of the largest size a runner
/// sends, and the notices before it. The guest waits for each call's reply, so a runner has at most one call, then its
/// outcome, queued beyond the notices, and the messages queued are bounded with it.
const ROUTE_BYTES: usize = 2 * RESPONSE_BYTES;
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
            attach_response::Message::Event(event) => {
                connection.route(event.invocation, |route| route.admit_event(event))
            }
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

/// What the runner may still send an invocation, and what it has sent that the invocation hasn't read.
struct Route {
    incoming: mpsc::UnboundedSender<(Incoming, usize)>,
    queued: Arc<AtomicUsize>,
    notices: u32,
    /// A call is waiting for its reply, so the guest can do nothing until it gets one.
    waiting: bool,
}

impl Route {
    /// Queues `event`, unless the runner broke the protocol sending it.
    fn admit_event(&mut self, event: Event) -> Option<()> {
        if self.waiting {
            return None;
        }
        if matches!(event.kind, Some(Kind::Call(_))) {
            self.waiting = true;
        } else {
            self.notices += 1;
            if self.notices > NOTICES {
                return None;
            }
        }
        let size = event.encoded_len();
        self.queue(Incoming::Event(event), size)
    }

    fn queue(&self, message: Incoming, size: usize) -> Option<()> {
        if self.queued.fetch_add(size, Ordering::AcqRel) + size > ROUTE_BYTES {
            return None;
        }
        let _ = self.incoming.send((message, size));
        Some(())
    }
}

/// An invocation's messages from the runner.
pub(crate) struct Routed {
    incoming: mpsc::UnboundedReceiver<(Incoming, usize)>,
    queued: Arc<AtomicUsize>,
}

impl Routed {
    pub async fn recv(&mut self) -> Option<Incoming> {
        let (message, size) = self.incoming.recv().await?;
        self.queued.fetch_sub(size, Ordering::AcqRel);
        Some(message)
    }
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
    fn route(&self, id: u64, message: impl FnOnce(&mut Route) -> Option<()>) -> bool {
        let mut state = self.state();
        let Some(route) = state.routes.get_mut(&id) else { return true };
        message(route).is_some()
    }

    fn finish(&self, outcome: Outcome) -> bool {
        let route = self.state().routes.remove(&outcome.invocation);
        let Some(route) = route else { return true };
        let size = outcome.encoded_len();
        route.queue(Incoming::Outcome(outcome), size).is_some()
    }

    pub fn send(&self, message: attach_request::Message) -> Result<(), Lost> {
        if let attach_request::Message::Reply(reply) = &message
            && let Some(route) = self.state().routes.get_mut(&reply.invocation)
        {
            route.waiting = false;
        }
        let outgoing = self.outgoing.lock().unwrap_or_else(PoisonError::into_inner);
        let outgoing = outgoing.as_ref().ok_or(Lost)?;
        outgoing.send(AttachRequest { message: Some(message) }).map_err(|_| Lost)
    }

    /// Starts routing a new invocation's messages, returning its ID.
    pub fn open(&self) -> Result<(u64, Routed), Lost> {
        let (incoming, receiver) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state();
        if state.closed {
            return Err(Lost);
        }
        state.routes.insert(id, Route { incoming, queued: queued.clone(), notices: 0, waiting: false });
        Ok((id, Routed { incoming: receiver, queued }))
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

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use chunk_proto::runner::v1::{
        AttachRequest, AttachResponse, Call, Event, Invoke,
        runner_server::{Runner, RunnerServer},
    };
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, Status, Streaming};

    use super::*;

    /// A runner that answers every invocation with two calls at once.
    struct Eager;

    #[tonic::async_trait]
    impl Runner for Eager {
        type AttachStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<AttachResponse, Status>> + Send>>;

        async fn attach(
            &self,
            request: Request<Streaming<AttachRequest>>,
        ) -> Result<Response<Self::AttachStream>, Status> {
            let mut requests = request.into_inner();
            let (responses, receiver) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Ok(Some(AttachRequest { message: Some(attach_request::Message::Invoke(invoke)) })) =
                    requests.message().await
                {
                    for sequence in 1..=2 {
                        let call = Call { op: "read".into(), request: Vec::new() };
                        let event = Event { invocation: invoke.invocation, sequence, kind: Some(Kind::Call(call)) };
                        let _ = responses
                            .send(Ok(AttachResponse { message: Some(attach_response::Message::Event(event)) }));
                    }
                }
            });
            Ok(Response::new(Box::pin(UnboundedReceiverStream::new(receiver))))
        }
    }

    #[tokio::test]
    async fn a_second_call_before_the_first_is_answered_closes_the_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(RunnerServer::new(Eager))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let client = Client::new(&format!("http://{address}"), "credential").unwrap();
        let connection = client.connection().await.unwrap();
        let (id, mut incoming) = connection.open().unwrap();
        connection.send(attach_request::Message::Invoke(Invoke { invocation: id, ..Invoke::default() })).unwrap();

        assert!(matches!(incoming.recv().await, Some(Incoming::Event(Event { sequence: 1, .. }))));
        assert!(incoming.recv().await.is_none());
        assert!(connection.closed());
    }
}
