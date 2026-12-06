use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;

use crate::{Error, transaction::Profile};

pub(crate) fn initialize(runtime: &mut JsRuntime) {
    runtime.op_state().borrow_mut().put(None::<Profile>);
}

pub(crate) fn begin(runtime: &mut JsRuntime, timestamp: i64, seed: u64) -> Result<(), Error> {
    runtime.op_state().borrow_mut().put(Some(Profile::new(timestamp, seed)?));
    Ok(())
}

pub(crate) fn end(runtime: &mut JsRuntime) -> Vec<crate::Log> {
    runtime.op_state().borrow_mut().borrow_mut::<Option<Profile>>().take().map_or_else(Vec::new, Profile::into_logs)
}

fn profile(state: &mut OpState) -> Result<&mut Profile, JsErrorBox> {
    state
        .borrow_mut::<Option<Profile>>()
        .as_mut()
        .ok_or_else(|| JsErrorBox::generic("Invocation time and randomness unavailable during initialization"))
}

#[op2(fast)]
#[allow(clippy::cast_precision_loss)]
fn op_chunk_now(state: &mut OpState) -> Result<f64, JsErrorBox> {
    let timestamp = profile(state)?.timestamp() as f64;
    if let Some(capabilities) = state.borrow_mut::<Option<crate::capabilities::Capabilities>>().as_mut() {
        capabilities.transaction.read_time();
    }
    Ok(timestamp)
}

#[op2(fast)]
fn op_chunk_random(state: &mut OpState) -> Result<f64, JsErrorBox> {
    Ok(profile(state)?.random())
}

#[op2(fast)]
fn op_chunk_log(state: &mut OpState, #[string] level: &str, #[string] message: &str) -> Result<(), JsErrorBox> {
    Ok(profile(state)?.log(level, message)?)
}

#[op2(fast)]
fn op_chunk_digest(
    #[string] algorithm: &str,
    #[buffer] input: &[u8],
    #[buffer] output: &mut [u8],
) -> Result<(), JsErrorBox> {
    let bytes = crate::transaction::digest(algorithm, input)?;
    if output.len() != bytes.len() {
        return Err(JsErrorBox::type_error("Invalid digest output"));
    }
    output.copy_from_slice(&bytes);
    Ok(())
}

deno_core::extension!(chunk_profile, ops = [op_chunk_now, op_chunk_random, op_chunk_log, op_chunk_digest]);
