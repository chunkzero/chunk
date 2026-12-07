//! The responses a stream has queued for its core, bounded in messages and bytes. A core that doesn't read them fast
//! enough loses its stream and the queue, rather than growing the runner's memory.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
};

use chunk_proto::runner::v1::AttachResponse;
use prost::Message;
use tokio_stream::Stream;
use tokio_util::sync::CancellationToken;
use tonic::Status;

use crate::{connections::Attached, tenants::Charge};

/// The most responses a stream may have queued, and the most bytes they may hold.
const MESSAGES: usize = 16 * 1024;
const BYTES: usize = 64 << 20;

type Item = Result<AttachResponse, Status>;

#[derive(Default)]
struct State {
    items: VecDeque<(Item, usize)>,
    bytes: usize,
    /// No more responses will be queued; the stream ends once the queue drains.
    finished: bool,
    /// The queue exceeded its bounds and was dropped.
    overflowed: bool,
    /// The stream's response side was dropped.
    abandoned: bool,
    waker: Option<Waker>,
}

struct Queue {
    state: Mutex<State>,
    overflow: CancellationToken,
}

impl State {
    fn wake(&mut self) {
        if let Some(waker) = self.waker.take() {
            waker.wake();
        }
    }
}

impl Queue {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The sending side of a stream's responses.
#[derive(Clone)]
pub(crate) struct Outgoing {
    queue: Arc<Queue>,
}

/// The responses of one stream, which end when it finishes or overflows. It keeps the environment's stream slot, and
/// its connection open, until the transport has dropped it.
pub(crate) struct Responses {
    queue: Arc<Queue>,
    reported: bool,
    _attached: (Arc<Charge>, Option<Attached>),
}

pub(crate) fn channel(attached: Arc<Charge>, connection: Option<Attached>) -> (Outgoing, Responses) {
    let queue = Arc::new(Queue { state: Mutex::default(), overflow: CancellationToken::new() });
    (Outgoing { queue: queue.clone() }, Responses { queue, reported: false, _attached: (attached, connection) })
}

impl Outgoing {
    /// Queues `response`, or drops the queue and ends the stream with an error if it holds too much.
    pub fn send(&self, response: AttachResponse) {
        let size = response.encoded_len();
        let mut state = self.queue.state();
        if state.finished || state.overflowed || state.abandoned {
            return;
        }
        if state.items.len() >= MESSAGES || state.bytes + size > BYTES {
            state.overflowed = true;
            state.items.clear();
            state.bytes = 0;
            let waker = state.waker.take();
            drop(state);
            self.queue.overflow.cancel();
            if let Some(waker) = waker {
                waker.wake();
            }
            return;
        }
        state.bytes += size;
        state.items.push_back((Ok(response), size));
        state.wake();
    }

    /// Queues the status that ends the stream, after the responses already queued.
    pub fn end(&self, status: Status) {
        let mut state = self.queue.state();
        if state.finished || state.overflowed || state.abandoned {
            return;
        }
        state.items.push_back((Err(status), 0));
        state.finished = true;
        state.wake();
    }

    /// Stops accepting responses; the stream ends once the queued ones are read.
    pub fn finish(&self) {
        let mut state = self.queue.state();
        state.finished = true;
        state.wake();
    }

    /// Resolves once the queue overflowed.
    pub async fn overflowed(&self) {
        self.queue.overflow.cancelled().await;
    }
}

impl Stream for Responses {
    type Item = Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Item>> {
        let mut state = self.queue.state();
        if state.overflowed {
            drop(state);
            return Poll::Ready(if std::mem::replace(&mut self.reported, true) {
                None
            } else {
                Some(Err(Status::resource_exhausted("the core isn't reading responses fast enough")))
            });
        }
        if let Some((item, size)) = state.items.pop_front() {
            state.bytes -= size;
            return Poll::Ready(Some(item));
        }
        if state.finished {
            return Poll::Ready(None);
        }
        state.waker = Some(cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for Responses {
    fn drop(&mut self) {
        let mut state = self.queue.state();
        state.abandoned = true;
        state.items.clear();
        state.bytes = 0;
    }
}
