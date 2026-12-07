//! A core's link to a function runner: one stream that every invocation shares, reopened once it breaks.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use bytes::Bytes;
use chunk_proto::runner::v1::{
    AttachRequest, AttachResponse, Cancel, Event, Invoke, Load, Outcome, attach_request, attach_response, event::Kind,
    runner_client::RunnerClient,
};
use prost::Message;
use tokio::sync::{mpsc, oneshot};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};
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
/// The most requests and bytes a stream may have queued for the runner to read. A runner that falls further behind
/// loses its stream and the queue; the calls on it run again on a new one, within their deadlines.
const REQUEST_MESSAGES: usize = 16 * 1024;
const REQUEST_QUEUE_BYTES: usize = 64 << 20;
/// How long opening a stream may take, from connecting to the runner's response headers.
const ATTACH_TIMEOUT: Duration = Duration::from_secs(10);
/// The first and the longest wait between attempts to open a stream. Every attempt doubles the wait before the next,
/// until a stream proves healthy.
const MIN_BACKOFF: Duration = Duration::from_millis(10);
const MAX_BACKOFF: Duration = Duration::from_secs(1);
/// How long a stream must stay open to count as healthy without completing an invocation.
const HEALTHY: Duration = Duration::from_secs(5);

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
    link: tokio::sync::Mutex<Link>,
}

/// The open stream, and when the next may be opened. Callers wait on the one lock, so they share the wait.
struct Link {
    current: Option<Arc<Connection>>,
    backoff: Duration,
    next_attempt: Instant,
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
        let link = Link { current: None, backoff: MIN_BACKOFF, next_attempt: Instant::now() };
        Ok(Self { endpoint, credential, runtime: Some(runtime), link: tokio::sync::Mutex::new(link) })
    }

    fn runtime(&self) -> &tokio::runtime::Runtime {
        self.runtime.as_ref().expect("runtime lives until drop")
    }

    /// Runs `future` to completion on the client's threads. Call it outside any async context.
    pub fn block_on<F: Future>(&self, future: F) -> F::Output {
        self.runtime().block_on(future)
    }

    /// The open stream, or a new one once the backoff since the last attempt has passed. A stream that completed an
    /// invocation or stayed open for [`HEALTHY`] resets the backoff once it closes.
    pub async fn connection(&self) -> Result<Arc<Connection>, String> {
        let mut link = self.link.lock().await;
        if let Some(connection) = link.current.take() {
            if !connection.closed() {
                link.current = Some(connection.clone());
                return Ok(connection);
            }
            if connection.healthy() {
                link.backoff = MIN_BACKOFF;
                link.next_attempt = Instant::now();
            }
        }
        tokio::time::sleep_until(link.next_attempt.into()).await;
        link.next_attempt = Instant::now() + link.backoff;
        link.backoff = (link.backoff * 2).min(MAX_BACKOFF);
        // A caller that gives up stops the attempt with it, dropping whatever it opened.
        let opening = attach(self.endpoint.clone(), self.credential.clone());
        let opening = AbortOnDropHandle::new(self.runtime().spawn(opening));
        let (connection, responses) = opening.await.map_err(|error| error.to_string())??;
        self.runtime().spawn(read(connection.clone(), responses));
        link.current = Some(connection.clone());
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

/// Opens a stream, returning it with the runner's responses for a reader the caller starts once it holds both.
async fn attach(
    endpoint: Endpoint,
    credential: MetadataValue<Ascii>,
) -> Result<(Arc<Connection>, Streaming<AttachResponse>), String> {
    let handshake = async {
        let channel = endpoint.connect().await.map_err(|error| format!("cannot reach the function runner: {error}"))?;
        let mut client = RunnerClient::new(channel)
            .max_decoding_message_size(RESPONSE_BYTES)
            .max_encoding_message_size(REQUEST_BYTES);
        let (outgoing, requests) = mpsc::channel(REQUEST_MESSAGES);
        let queued = Arc::new(AtomicUsize::new(0));
        let unqueued = queued.clone();
        let requests = ReceiverStream::new(requests).map(move |(request, size): (AttachRequest, usize)| {
            unqueued.fetch_sub(size, Ordering::AcqRel);
            request
        });
        let mut request = tonic::Request::new(requests);
        request.metadata_mut().insert("authorization", credential);
        let responses = client.attach(request).await.map_err(|status| format!("function runner refused: {status}"))?;
        let connection = Arc::new(Connection {
            outgoing: Mutex::new(Some(outgoing)),
            queued,
            closing: CancellationToken::new(),
            state: Mutex::default(),
            next: AtomicU64::new(1),
            opened: Instant::now(),
            completed: AtomicBool::new(false),
        });
        Ok((connection, responses.into_inner()))
    };
    tokio::time::timeout(ATTACH_TIMEOUT, handshake)
        .await
        .unwrap_or_else(|_| Err("the function runner didn't answer in time".into()))
}

/// Routes the runner's messages to the invocations and loads waiting for them, until the stream ends, the connection
/// closes or the runner breaks the protocol.
async fn read(connection: Arc<Connection>, mut responses: Streaming<AttachResponse>) {
    loop {
        let message = tokio::select! {
            () = connection.closing.cancelled() => break,
            message = responses.message() => message,
        };
        let Ok(Some(AttachResponse { message: Some(message) })) = message else { break };
        let delivered = match message {
            attach_response::Message::Event(event) => {
                connection.route(event.invocation, |route| route.admit_event(event))
            }
            attach_response::Message::Outcome(outcome) => connection.finish(outcome),
            attach_response::Message::Loaded(loaded) => {
                let result = if loaded.error.is_empty() { Ok(()) } else { Err(loaded.error) };
                for (_, waiter) in connection.state().loads.remove(loaded.module.as_slice()).unwrap_or_default() {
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

type Loaded = oneshot::Sender<Result<(), String>>;

#[derive(Default)]
struct State {
    closed: bool,
    routes: HashMap<u64, Route>,
    /// The callers waiting for each module's load, by waiter ID. A caller that stops waiting leaves its entry.
    loads: HashMap<Vec<u8>, Vec<(u64, Loaded)>>,
}

/// One open stream to the runner.
pub(crate) struct Connection {
    /// Requests for the runner to read, with their sizes, bounded in count and bytes.
    outgoing: Mutex<Option<mpsc::Sender<(AttachRequest, usize)>>>,
    /// The bytes of `outgoing` the runner hasn't read.
    queued: Arc<AtomicUsize>,
    /// Ends the read task once the connection closes, dropping the transport stream with it.
    closing: CancellationToken,
    state: Mutex<State>,
    next: AtomicU64,
    opened: Instant,
    /// An invocation completed on the stream.
    completed: AtomicBool,
}

impl Connection {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn closed(&self) -> bool {
        self.state().closed
    }

    fn healthy(&self) -> bool {
        self.completed.load(Ordering::Acquire) || self.opened.elapsed() >= HEALTHY
    }

    /// Records that an invocation completed on the stream, so losing it later doesn't back off the next.
    pub fn completed(&self) {
        self.completed.store(true, Ordering::Release);
    }

    fn close(&self) {
        self.outgoing.lock().unwrap_or_else(PoisonError::into_inner).take();
        self.closing.cancel();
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
        self.enqueue(|| Ok(message))
    }

    /// Queues the request `message` makes, closing the connection if the runner isn't reading. `message` runs while
    /// the queue is locked, so requests reach the runner in the order their messages were made.
    fn enqueue(&self, message: impl FnOnce() -> Result<attach_request::Message, Lost>) -> Result<(), Lost> {
        let accepted = {
            let outgoing = self.outgoing.lock().unwrap_or_else(PoisonError::into_inner);
            let outgoing = outgoing.as_ref().ok_or(Lost)?;
            let request = AttachRequest { message: Some(message()?) };
            let size = request.encoded_len();
            let queued = self.queued.fetch_add(size, Ordering::AcqRel) + size;
            queued <= REQUEST_QUEUE_BYTES && outgoing.try_send((request, size)).is_ok()
        };
        if !accepted {
            tracing::warn!("function runner isn't reading requests; reconnecting");
            self.close();
            return Err(Lost);
        }
        Ok(())
    }

    /// Sends `invoke` under a new ID and routes its messages, returning the ID. IDs reach the runner in increasing
    /// order, as the protocol requires.
    pub fn invoke(&self, invoke: Invoke) -> Result<(u64, Routed), Lost> {
        let (incoming, receiver) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        let route = Route { incoming, queued: queued.clone(), notices: 0, waiting: false };
        let mut id = 0;
        self.enqueue(|| {
            id = self.next.fetch_add(1, Ordering::Relaxed);
            let mut state = self.state();
            if state.closed {
                return Err(Lost);
            }
            state.routes.insert(id, route);
            Ok(attach_request::Message::Invoke(Invoke { invocation: id, ..invoke }))
        })?;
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
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let first = {
            let mut state = self.state();
            if state.closed {
                return Err(Lost);
            }
            let waiters = state.loads.entry(hash.to_vec()).or_default();
            waiters.push((id, loaded));
            waiters.len() == 1
        };
        // A caller that stops waiting leaves, and the last to leave lets the next caller send the load again.
        let _waiting = Waiting { connection: self, hash: hash.to_vec(), id };
        if first {
            self.send(attach_request::Message::Load(Load { module: hash.to_vec(), wasm }))?;
        }
        receiver.await.map_err(|_| Lost)
    }
}

/// A caller's place among the waiters for a module's load.
struct Waiting<'a> {
    connection: &'a Connection,
    hash: Vec<u8>,
    id: u64,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut state = self.connection.state();
        if let Some(waiters) = state.loads.get_mut(&self.hash) {
            waiters.retain(|(id, _)| *id != self.id);
            if waiters.is_empty() {
                state.loads.remove(&self.hash);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;

    use chunk_proto::runner::v1::{
        AttachRequest, AttachResponse, Call, Event,
        runner_server::{Runner, RunnerServer},
    };
    use tokio::net::TcpListener;
    use tokio_stream::wrappers::{TcpListenerStream, UnboundedReceiverStream};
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
        let (_, mut incoming) = connection.invoke(Invoke::default()).unwrap();

        assert!(matches!(incoming.recv().await, Some(Incoming::Event(Event { sequence: 1, .. }))));
        assert!(incoming.recv().await.is_none());
        assert!(connection.closed());
    }

    /// A runner that accepts streams and holds them open, reading requests only if `reads`, and never answers.
    struct Stalled {
        reads: bool,
        requests: mpsc::UnboundedSender<AttachRequest>,
    }

    #[tonic::async_trait]
    impl Runner for Stalled {
        type AttachStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<AttachResponse, Status>> + Send>>;

        async fn attach(
            &self,
            request: Request<Streaming<AttachRequest>>,
        ) -> Result<Response<Self::AttachStream>, Status> {
            let mut requests = request.into_inner();
            let (reads, forward) = (self.reads, self.requests.clone());
            tokio::spawn(async move {
                if !reads {
                    std::future::pending::<()>().await;
                }
                while let Ok(Some(request)) = requests.message().await {
                    let _ = forward.send(request);
                }
            });
            Ok(Response::new(Box::pin(tokio_stream::pending())))
        }
    }

    async fn stalled(reads: bool) -> (Client, mpsc::UnboundedReceiver<AttachRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (requests, received) = mpsc::unbounded_channel();
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(RunnerServer::new(Stalled { reads, requests }))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        (Client::new(&format!("http://{address}"), "credential").unwrap(), received)
    }

    #[tokio::test]
    async fn a_runner_that_stops_reading_requests_loses_the_connection() {
        let (client, _received) = stalled(false).await;
        let connection = client.connection().await.unwrap();
        let invoke = Invoke { arguments: vec![0; 1 << 20], ..Invoke::default() };
        let lost = (0..1_000).any(|_| connection.invoke(invoke.clone()).is_err());

        assert!(lost && connection.closed());
        assert!(connection.send(attach_request::Message::Cancel(Cancel { invocation: 0 })).is_err());
    }

    /// A runner that accepts every stream and ends it at once, counting them.
    struct Closing(Arc<AtomicUsize>);

    #[tonic::async_trait]
    impl Runner for Closing {
        type AttachStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<AttachResponse, Status>> + Send>>;

        async fn attach(&self, _: Request<Streaming<AttachRequest>>) -> Result<Response<Self::AttachStream>, Status> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(Response::new(Box::pin(tokio_stream::empty())))
        }
    }

    #[tokio::test]
    async fn streams_that_close_at_once_are_reopened_with_backoff() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let attaches = Arc::new(AtomicUsize::new(0));
        tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(RunnerServer::new(Closing(attaches.clone())))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );
        let client = Arc::new(Client::new(&format!("http://{address}"), "credential").unwrap());
        // Concurrent callers share one backoff, each reopening as soon as it lets them.
        let callers = (0..4).map(|_| {
            let client = client.clone();
            tokio::spawn(async move {
                loop {
                    let connection = client.connection().await.unwrap();
                    connection.closing.cancelled().await;
                }
            })
        });
        let callers: Vec<_> = callers.collect();
        tokio::time::sleep(Duration::from_secs(1)).await;
        for caller in callers {
            caller.abort();
        }

        // 10, 20, 40, ... ms apart: 7 attempts fit in a second.
        let attaches = attaches.load(Ordering::Relaxed);
        assert!((2..=8).contains(&attaches), "{attaches} attaches");
    }

    #[tokio::test]
    async fn a_load_nobody_waits_for_anymore_is_sent_again_to_the_next_caller() {
        let (client, mut received) = stalled(true).await;
        let connection = client.connection().await.unwrap();
        let hash = [7; 32];
        for _ in 0..2 {
            let load = connection.load(&hash, Bytes::from_static(b"wasm"));
            assert!(tokio::time::timeout(Duration::from_millis(100), load).await.is_err());
            let request = tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap().unwrap();
            assert!(matches!(request.message, Some(attach_request::Message::Load(_))));
        }
        assert!(connection.state().loads.is_empty());
    }
}
