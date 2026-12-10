//! One invocation: its wait for instance slots, its guest, and the host that forwards what the guest does to its core.

use std::{
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{
    modules::Module,
    outgoing::Outgoing,
    slots::{Slots, Turn},
    tenants::Tenant,
};
use chunk_proto::runner::v1::{
    AttachResponse, Call, ClockRead, Event, Failure, Invoke, Outcome, Output, Reason, Reply, Started,
    attach_response::Message, event::Kind, outcome::Result as Ended,
};
use chunk_wasm::{CallError, Clock, HostError, LogStream};
use tokio::sync::mpsc;

/// Why a call stopped once its stream stopped routing replies to it: the stream ended or cancelled it.
const ABANDONED: &str = "the invocation's stream ended";

/// What an invocation needs beside its request.
pub(crate) struct Context {
    pub module: Module,
    /// The environment, whose instance slot the invocation takes and keeps its budgets alive while it runs.
    pub tenant: Arc<Tenant>,
    pub slots: Arc<Slots>,
    pub outgoing: Outgoing,
    pub replies: mpsc::Receiver<Reply>,
}

/// Runs `invoke` once [`Slots`] admit it, returning its outcome, or none once its stream stopped routing replies to it.
/// It runs for at most its timeout, which is capped at the longest any function may run.
pub(crate) async fn run(invoke: Invoke, context: Context) -> Option<Outcome> {
    let Context { module, tenant, slots, outgoing, replies } = context;
    let timeout = Duration::from_millis(invoke.timeout_ms.into()).min(chunk_contract::MAX_EXECUTION);
    let deadline = Instant::now() + timeout;
    let events = Arc::new(AtomicU64::new(0));
    let call = async {
        let admitted = slots.admit(&tenant, invoke.class()).await;
        let timestamp = u64::try_from(invoke.timestamp)
            .ok()
            .and_then(|milliseconds| milliseconds.checked_mul(1_000_000))
            .ok_or_else(|| CallError::Host("timestamp is outside the wasm clock's range".into()))?;
        let forward = Forward {
            invocation: invoke.invocation,
            outgoing,
            replies,
            events: events.clone(),
            turn: admitted.turn.clone(),
            started: false,
            timestamp,
            random: invoke.seed,
            clock_read: false,
            logs: chunk_contract::Logs::default(),
        };
        module.call(forward, &invoke.function, &invoke.arguments, deadline).await
    };
    let result = tokio::time::timeout_at(deadline.into(), call).await.unwrap_or(Err(CallError::Deadline));
    if matches!(&result, Err(CallError::Host(message)) if message == ABANDONED) {
        return None;
    }
    let result = match result {
        Ok(output) => Ended::Output(output),
        Err(error) => Ended::Failure(failure(error)),
    };
    Some(Outcome { invocation: invoke.invocation, events: events.load(Ordering::Acquire), result: Some(result) })
}

/// An outcome that ends `invocation` before it runs.
pub(crate) fn refused(invocation: u64, reason: Reason, message: &str) -> AttachResponse {
    let failure = Failure { reason: reason.into(), message: message.into(), body: Vec::new() };
    let outcome = Outcome { invocation, events: 0, result: Some(Ended::Failure(failure)) };
    AttachResponse { message: Some(Message::Outcome(outcome)) }
}

fn failure(error: CallError) -> Failure {
    let (reason, message, body) = match error {
        CallError::Deadline => (Reason::Deadline, String::new(), Vec::new()),
        CallError::OutOfMemory => (Reason::OutOfMemory, String::new(), Vec::new()),
        CallError::MessageTooLarge => (Reason::MessageTooLarge, String::new(), Vec::new()),
        CallError::Trap(message) => (Reason::Trap, message, Vec::new()),
        CallError::Abi(message) => (Reason::Abi, message, Vec::new()),
        CallError::Host(message) => (Reason::Host, message, Vec::new()),
        CallError::Instantiate(message) => (Reason::Instantiate, message, Vec::new()),
        CallError::Failed(body) => (Reason::Failed, String::new(), body),
    };
    Failure { reason: reason.into(), message, body }
}

/// The host of one guest on the runner. It forwards each `chunk.call` to the core and waits for its reply, and tells
/// the core what else the guest did. The clock and randomness come from the invocation's timestamp and seed, as they
/// would in core's own engine.
pub(crate) struct Forward {
    invocation: u64,
    outgoing: Outgoing,
    replies: mpsc::Receiver<Reply>,
    events: Arc<AtomicU64>,
    turn: Turn,
    started: bool,
    /// The invocation's time, in nanoseconds.
    timestamp: u64,
    random: u64,
    clock_read: bool,
    /// Mirrors the core's log budget, so only output the core keeps is sent.
    logs: chunk_contract::Logs,
}

impl Forward {
    /// Sends the guest's next event, returning its sequence.
    fn send(&mut self, kind: Kind) -> u64 {
        let sequence = self.events.fetch_add(1, Ordering::AcqRel) + 1;
        let event = Event { invocation: self.invocation, sequence, kind: Some(kind) };
        self.outgoing.send(AttachResponse { message: Some(Message::Event(event)) });
        sequence
    }
}

impl chunk_wasm::Host for Forward {
    fn call(
        &mut self,
        op: &str,
        request: &[u8],
        _max_reply: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send {
        if op == "log" {
            let _ = self.logs.serve(request);
        }
        let sequence = self.send(Kind::Call(Call { op: op.into(), request: request.to_vec() }));
        async move {
            self.turn.park();
            let reply = self.replies.recv().await.ok_or_else(|| HostError::Fatal(ABANDONED.into()))?;
            self.turn.resume().await;
            if reply.sequence != sequence {
                return Err(HostError::Fatal("core replied out of order".into()));
            }
            if reply.rejected { Err(HostError::Reject(reply.body.into())) } else { Ok(reply.body.into()) }
        }
    }

    fn preempt(&mut self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        self.turn.preempt()
    }

    fn started(&mut self) {
        self.started = true;
        self.send(Kind::Started(Started {}));
    }

    fn log(&mut self, stream: LogStream, bytes: &[u8]) {
        let stderr = stream == LogStream::Stderr;
        if self.logs.output(stderr, bytes) {
            self.send(Kind::Output(Output { stderr, data: bytes.to_vec() }));
        }
    }

    fn time(&mut self, clock: Clock) -> u64 {
        if clock == Clock::Monotonic || !self.started {
            return 0;
        }
        if !self.clock_read {
            self.clock_read = true;
            self.send(Kind::ClockRead(ClockRead {}));
        }
        self.timestamp
    }

    fn random(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        if !self.started {
            return Err(chunk_contract::TOP_LEVEL_RANDOMNESS.into());
        }
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&chunk_contract::next_random(&mut self.random).to_le_bytes()[..chunk.len()]);
        }
        Ok(())
    }
}
