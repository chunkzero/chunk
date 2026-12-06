use deno_core::{OpState, op2};
use deno_error::JsErrorBox;

use crate::{
    ReadHost,
    transaction::{Refusal, Transaction},
};

pub(crate) struct Capabilities {
    pub generation: u32,
    pub transaction: Transaction<Box<dyn ReadHost>>,
}

impl From<Refusal> for JsErrorBox {
    fn from(refusal: Refusal) -> Self {
        match refusal {
            Refusal::Error(message) => JsErrorBox::generic(message),
            Refusal::Range(message) => JsErrorBox::range_error(message),
            Refusal::Type(message) => JsErrorBox::type_error(message),
            Refusal::Json(error) => JsErrorBox::from_err(error),
        }
    }
}

fn current(state: &mut OpState, generation: u32) -> Option<&mut Capabilities> {
    state.borrow_mut::<Option<Capabilities>>().as_mut().filter(|capabilities| capabilities.generation == generation)
}

#[op2]
#[string]
fn op_chunk_read(state: &mut OpState, generation: u32, #[string] request: &str) -> Result<String, JsErrorBox> {
    let capabilities =
        current(state, generation).ok_or_else(|| JsErrorBox::generic("Invocation capability expired"))?;
    Ok(capabilities.transaction.read(request)?)
}

#[op2(fast)]
fn op_chunk_write(state: &mut OpState, generation: u32, #[string] request: &str) -> Result<(), JsErrorBox> {
    let capabilities =
        current(state, generation).ok_or_else(|| JsErrorBox::generic("Invocation capability expired"))?;
    Ok(capabilities.transaction.write(request)?)
}

#[op2]
#[string]
fn op_chunk_schedule(state: &mut OpState, generation: u32, #[string] request: &str) -> Result<String, JsErrorBox> {
    let capabilities = current(state, generation)
        .ok_or_else(|| JsErrorBox::generic("Mutation scheduler capability expired or unavailable"))?;
    Ok(capabilities.transaction.schedule(request)?)
}

#[op2(fast)]
fn op_chunk_caller(state: &mut OpState, generation: u32) {
    if let Some(capabilities) = current(state, generation) {
        capabilities.transaction.read_caller();
    }
}

deno_core::extension!(chunk_capabilities, ops = [op_chunk_read, op_chunk_write, op_chunk_caller, op_chunk_schedule]);
