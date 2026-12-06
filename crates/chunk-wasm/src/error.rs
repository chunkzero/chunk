/// Building a runtime or loading a module failed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid runtime configuration: {0}")]
    Config(String),
    #[error("cannot compile module: {0}")]
    Compile(String),
    #[error("module does not implement the chunk ABI: {0}")]
    Abi(String),
}

/// One call failed. Its instance has been discarded; the module stays usable.
#[derive(Debug, thiserror::Error)]
pub enum CallError {
    #[error("call exceeded its deadline")]
    Deadline,
    #[error("guest exceeded its memory or table limit")]
    OutOfMemory,
    #[error("guest trapped: {0}")]
    Trap(String),
    #[error("a message exceeded the call's byte limit")]
    MessageTooLarge,
    #[error("guest broke the chunk ABI: {0}")]
    Abi(String),
    #[error("host failed: {0}")]
    Host(String),
    #[error("cannot instantiate module: {0}")]
    Instantiate(String),
    /// The guest function reported an error. The bytes are its error body.
    #[error("guest function failed")]
    Failed(Vec<u8>),
}

/// A host-side reason to stop a guest, carried through wasmtime as a trap.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Fault {
    #[error("deadline exceeded")]
    Deadline,
    #[error("resource limit exceeded")]
    OutOfMemory,
    #[error("message too large")]
    MessageTooLarge,
    #[error("{0}")]
    Abi(String),
    #[error("{0}")]
    Host(String),
    #[error("guest exited with status {0}")]
    Exit(i32),
    #[error("{0}")]
    Panic(String),
}

impl Fault {
    pub(crate) fn abi(message: impl Into<String>) -> wasmtime::Error {
        Self::Abi(message.into()).into()
    }
}

/// Classifies a wasmtime error; `other` wraps errors that are neither a
/// [`Fault`] nor a trap.
pub(crate) fn classify(error: &wasmtime::Error, other: fn(String) -> CallError) -> CallError {
    if let Some(fault) = error.downcast_ref::<Fault>() {
        return match fault {
            Fault::Deadline => CallError::Deadline,
            Fault::OutOfMemory => CallError::OutOfMemory,
            Fault::MessageTooLarge => CallError::MessageTooLarge,
            Fault::Abi(message) => CallError::Abi(message.clone()),
            Fault::Host(message) => CallError::Host(message.clone()),
            Fault::Exit(_) | Fault::Panic(_) => CallError::Trap(fault.to_string()),
        };
    }
    if let Some(trap) = error.downcast_ref::<wasmtime::Trap>() {
        return CallError::Trap(trap.to_string());
    }
    other(error.to_string())
}
