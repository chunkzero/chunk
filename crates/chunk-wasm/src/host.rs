use std::pin::Pin;

/// The embedder's side of one call. A fresh value is moved into each call and
/// dropped with its instance.
pub trait Host: Send + 'static {
    /// Handles the guest's `chunk.call`. The guest stays parked until the
    /// future resolves or the call's deadline passes, whichever comes first.
    ///
    /// `max_reply` is the largest reply, in bytes, the call accepts; it is
    /// [`Config::max_message_bytes`](crate::Config::max_message_bytes). The
    /// reply is held outside the guest's memory limit, so refuse to build
    /// anything larger, for example with [`HostError::Fatal`] or a short
    /// [`HostError::Reject`]. A longer reply, in either variant, fails the
    /// call with [`CallError::MessageTooLarge`](crate::CallError::MessageTooLarge).
    ///
    /// The future is polled on the call's fiber stack, which is
    /// [`Config::async_stack_size`](crate::Config::async_stack_size) bytes
    /// (2 MiB by default) shared with the guest's frames. It must not block
    /// a thread, and a deep or CPU-heavy future can overflow the stack and
    /// abort the process. Offload such work, for example with `tokio::spawn`,
    /// and await its handle here.
    fn call(
        &mut self,
        op: &str,
        request: &[u8],
        max_reply: usize,
    ) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send;

    /// Called once the module's initialization has finished, before the call's export runs.
    fn started(&mut self) {}

    /// Called at each epoch tick the running guest reaches. A returned future runs before the guest continues, in
    /// place of the yield to the executor it otherwise makes, so the embedder can make a busy guest wait its turn.
    fn preempt(&mut self) -> Option<Pin<Box<dyn Future<Output = ()> + Send>>> {
        None
    }

    /// Receives bytes the guest wrote to stdout or stderr.
    fn log(&mut self, stream: LogStream, bytes: &[u8]);

    /// Answers WASI `clock_time_get`, in nanoseconds.
    fn time(&mut self, clock: Clock) -> u64;

    /// Answers WASI `random_get`, filling at most 64 KiB in place; larger
    /// requests get `EINVAL` without reaching the host.
    ///
    /// # Errors
    ///
    /// A refusal traps the guest and fails the call with
    /// [`CallError::Host`](crate::CallError::Host), carrying its message.
    fn random(&mut self, bytes: &mut [u8]) -> Result<(), String>;
}

/// Why [`Host::call`] did not produce a reply.
#[derive(Debug)]
pub enum HostError {
    /// The operation failed; these bytes reach the guest as an error reply.
    Reject(Vec<u8>),
    /// The call cannot continue. The guest is trapped and the call fails with
    /// [`CallError::Host`](crate::CallError::Host).
    Fatal(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    Realtime,
    Monotonic,
}
