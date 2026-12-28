//! Runs queries, mutations and actions on chunk-wasm, one fresh instance per call.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::Instant,
};

use super::{
    ActionHost, ActionInvocation, Cancellation, Execution, ExecutionError as Error, Invocation, Json, Limits, ReadHost,
    actions::ActionScope,
    transaction::{MESSAGE_BYTES, Profile, Transaction, action_duration, check_action_input, check_input},
};
use chunk_wasm::CallError;

use super::{
    Code,
    guest::{Capabilities, Guest, State, nanoseconds},
    remote,
};

pub(crate) type Runtime = chunk_wasm::Runtime<Guest>;
pub(crate) type Module = chunk_wasm::Module<Guest>;

/// The longest error message a failed call reports.
const ERROR_BYTES: usize = 64 * 1024;

/// A runtime for up to `instances` calls at once.
pub(super) fn runtime(instances: u32) -> crate::Result<Runtime> {
    let config = chunk_wasm::Config {
        max_memory: chunk_contract::MODULE_MEMORY_BYTES,
        max_message_bytes: chunk_contract::MODULE_MESSAGE_BYTES,
        // Host calls read the store on the call's fiber, so leave them room above the guest's frames.
        async_stack_size: 4 << 20,
        instances: Some(instances),
        ..chunk_wasm::Config::default()
    };
    Runtime::new(&config).map_err(|error| Error::Thrown(error.to_string()).into())
}

pub(super) fn load(runtime: &Runtime, wasm: &[u8]) -> crate::Result<Module> {
    runtime.load(wasm).map_err(|error| Error::Thrown(error.to_string()).into())
}

/// Runs a query or mutation on `executor`.
pub(super) fn transaction(
    executor: &tokio::runtime::Runtime,
    (module, limits, env): (&Code, Limits, &Json),
    invocation: Invocation,
    host: Box<dyn ReadHost + Send>,
    cancellation: &Cancellation,
    json_bytes: usize,
) -> Result<Execution, Error> {
    check_input(&invocation, json_bytes)?;
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let Invocation { export, arguments, caller, mode, timestamp, seed } = invocation;
    let state = State {
        started: false,
        profile: Profile::new(timestamp, seed)?,
        caller,
        env: env.clone(),
        capabilities: Capabilities::Transaction(Transaction::new(host, mode, cancellation.clone())),
    };
    let deadline = Instant::now() + limits.execution;
    let call = remote::Request {
        class: remote::Class::Transaction,
        function: &export,
        arguments: arguments.as_str().as_bytes(),
        timestamp,
        seed,
        deadline,
        load_exempt: true,
        transcript_bytes: limits.heap_bytes,
    };
    let (output, state) = run(executor, module, state, call, cancellation)?;
    let value = result(output, json_bytes)?;
    let (writes, jobs) = match state.capabilities {
        Capabilities::Transaction(transaction) => transaction.finish(),
        Capabilities::Action(_) => (Vec::new(), Vec::new()),
    };
    Ok(Execution { logs: state.profile.into_logs(), value, writes, jobs })
}

/// Runs an action on an executor of its own, until `invocation`'s deadline.
pub(super) fn action(
    module: &Code,
    invocation: ActionInvocation,
    host: Arc<dyn ActionHost>,
    cancellation: &Cancellation,
) -> Result<Execution, Error> {
    check_action_input(&invocation)?;
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let ActionInvocation { id, export, arguments, caller, timestamp, seed, deadline, env } = invocation;
    let duration = action_duration(deadline)?;
    let executor = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    let state = State {
        started: false,
        profile: Profile::new(timestamp, seed)?,
        caller,
        env,
        capabilities: Capabilities::Action(ActionScope::new(id, host, cancellation.clone(), duration)),
    };
    let call = remote::Request {
        class: remote::Class::Action,
        function: &export,
        arguments: arguments.as_str().as_bytes(),
        timestamp,
        seed,
        deadline,
        load_exempt: false,
        transcript_bytes: crate::limits::ACTION_HEAP_BYTES,
    };
    let ran = run(&executor, module, state, call, cancellation);
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Error::Deadline);
    }
    let (output, state) = ran?;
    let value = result(output, MESSAGE_BYTES)?;
    Ok(Execution { logs: state.profile.into_logs(), value, writes: Vec::new(), jobs: Vec::new() })
}

/// Runs `call` in a fresh instance whose host serves `state`, returning the guest's output and the state it left.
fn run(
    executor: &tokio::runtime::Runtime,
    module: &Code,
    state: State,
    call: remote::Request<'_>,
    cancellation: &Cancellation,
) -> Result<(Vec<u8>, State), Error> {
    if nanoseconds(call.timestamp).is_none() {
        return Err(Error::Invalid("timestamp is outside the wasm clock's range"));
    }
    let state = Arc::new(Mutex::new(state));
    let guest = Guest(state.clone());
    let output = executor.block_on(async {
        let call = async {
            match module {
                Code::Local(module) => module.call(guest, call.function, call.arguments, call.deadline).await,
                Code::Remote(module) => module.call(guest, call).await,
            }
        };
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(Error::Cancelled),
            output = call => output.map_err(failure),
        }
    })?;
    let state = Arc::into_inner(state).ok_or(Error::Invalid("guest outlived its call"))?;
    Ok((output, state.into_inner().unwrap_or_else(PoisonError::into_inner)))
}

/// Checks the guest's result is JSON of at most `json_bytes`.
fn result(output: Vec<u8>, json_bytes: usize) -> Result<String, Error> {
    if output.len() > json_bytes {
        return Err(Error::Invalid("result exceeds size limit"));
    }
    let output = String::from_utf8(output).map_err(|error| Error::Thrown(error.to_string()))?;
    // Durable outcomes use serde_json too; reject unsupported depth and Unicode before writes can commit.
    serde_json::from_str::<serde_json::Value>(&output).map_err(|error| Error::Thrown(error.to_string()))?;
    Ok(output)
}

/// The error a failed call reports.
fn failure(error: CallError) -> Error {
    match error {
        CallError::Deadline => Error::Deadline,
        CallError::OutOfMemory => Error::Heap,
        CallError::MessageTooLarge => Error::Invalid("message exceeds size limit"),
        CallError::Instantiate(message) => Error::Io(std::io::Error::other(message)),
        CallError::Failed(body) => Error::Thrown(truncated(String::from_utf8_lossy(&body).into_owned())),
        error @ (CallError::Trap(_) | CallError::Abi(_) | CallError::Host(_)) => {
            Error::Thrown(truncated(error.to_string()))
        }
    }
}

fn truncated(mut message: String) -> String {
    if message.len() > ERROR_BYTES {
        message.truncate(message.floor_char_boundary(ERROR_BYTES));
        message.push_str("… (truncated)");
    }
    message
}
