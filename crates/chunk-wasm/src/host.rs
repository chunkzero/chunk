/// The embedder's side of one call. A fresh value is moved into each call and
/// dropped with its instance.
pub trait Host: Send + 'static {
    /// Handles the guest's `chunk.call`. The guest stays parked until the
    /// future resolves or the call's deadline passes, whichever comes first.
    fn call(&mut self, op: &str, request: &[u8]) -> impl Future<Output = Result<Vec<u8>, HostError>> + Send;

    /// Receives bytes the guest wrote to stdout or stderr.
    fn log(&mut self, stream: LogStream, bytes: &[u8]);

    /// Answers WASI `clock_time_get`, in nanoseconds.
    fn time(&mut self, clock: Clock) -> u64;

    /// Answers WASI `random_get`.
    fn random(&mut self, bytes: &mut [u8]);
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
