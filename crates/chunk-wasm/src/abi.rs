use std::{ops::Range, time::Instant};

use wasmtime::{Caller, Extern, Linker, Memory};

use crate::{Host, HostError, call::State, error::Fault};

pub(crate) const MODULE: &str = "chunk";
pub(crate) const IMPORTS: [&str; 4] = ["call", "read", "output", "panic"];

pub(crate) fn add_to_linker<H: Host>(linker: &mut Linker<State<H>>) -> wasmtime::Result<()> {
    linker.func_wrap_async(
        MODULE,
        "call",
        |mut caller: Caller<'_, State<H>>,
         (op, op_len, request, request_len, out, out_cap): (i32, i32, i32, i32, i32, i32)| {
            Box::new(async move {
                let memory = memory(&mut caller)?;
                check_size(&caller, capacity(op_len))?;
                check_size(&caller, capacity(request_len))?;
                let op = String::from_utf8(read(&caller, memory, op, op_len)?)
                    .map_err(|_| Fault::abi("chunk.call op is not UTF-8"))?;
                let request = read(&caller, memory, request, request_len)?;
                if !caller.data().pending.is_empty() {
                    return Err(Fault::abi("chunk.call while a message is unread"));
                }
                let deadline = caller.data().deadline;
                if Instant::now() >= deadline {
                    return Err(Fault::Deadline.into());
                }
                let max_reply = caller.data().limits.message;
                let reply =
                    tokio::time::timeout_at(deadline.into(), caller.data_mut().host.call(&op, &request, max_reply))
                        .await
                        .map_err(|_| Fault::Deadline)?;
                if Instant::now() >= deadline {
                    return Err(Fault::Deadline.into());
                }
                let (bytes, ok) = match reply {
                    Ok(bytes) => (bytes, true),
                    Err(HostError::Reject(bytes)) => (bytes, false),
                    Err(HostError::Fatal(message)) => return Err(Fault::Host(message).into()),
                };
                check_size(&caller, bytes.len())?;
                let len = length(&bytes)?;
                deliver(&mut caller, memory, out, out_cap, bytes)?;
                Ok(if ok { len } else { -len - 1.0 })
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "read",
        |mut caller: Caller<'_, State<H>>, out: i32, out_cap: i32| -> wasmtime::Result<f64> {
            let memory = memory(&mut caller)?;
            let bytes = caller
                .data_mut()
                .pending
                .pop_front()
                .ok_or_else(|| Fault::abi("chunk.read with no message pending"))?;
            let len = length(&bytes)?;
            if bytes.len() <= capacity(out_cap) {
                write(&mut caller, memory, out, &bytes)?;
            } else {
                caller.data_mut().pending.push_front(bytes);
            }
            Ok(len)
        },
    )?;
    linker.func_wrap(
        MODULE,
        "output",
        |mut caller: Caller<'_, State<H>>, ptr: i32, len: i32| -> wasmtime::Result<f64> {
            let memory = memory(&mut caller)?;
            check_size(&caller, capacity(len))?;
            let bytes = read(&caller, memory, ptr, len)?;
            let written = length(&bytes)?;
            caller.data_mut().output = Some(bytes);
            Ok(written)
        },
    )?;
    linker.func_wrap(
        MODULE,
        "panic",
        |mut caller: Caller<'_, State<H>>, ptr: i32, len: i32| -> wasmtime::Result<()> {
            let memory = memory(&mut caller)?;
            check_size(&caller, capacity(len))?;
            let message = read(&caller, memory, ptr, len)?;
            Err(Fault::Panic(String::from_utf8_lossy(&message).into_owned()).into())
        },
    )?;
    Ok(())
}

/// Fails when a message of `len` bytes exceeds the call's message limit.
fn check_size<H>(caller: &Caller<'_, State<H>>, len: usize) -> wasmtime::Result<()> {
    if len > caller.data().limits.message { Err(Fault::MessageTooLarge.into()) } else { Ok(()) }
}

/// Writes `bytes` to the guest's buffer when it fits, and otherwise queues
/// them for `chunk.read`.
fn deliver<H>(
    caller: &mut Caller<'_, State<H>>,
    memory: Memory,
    out: i32,
    out_cap: i32,
    bytes: Vec<u8>,
) -> wasmtime::Result<()> {
    if bytes.len() <= capacity(out_cap) {
        write(caller, memory, out, &bytes)
    } else {
        // Queue a compact copy so a host buffer with spare capacity isn't retained.
        let bytes = if bytes.capacity() > bytes.len() { bytes.as_slice().to_vec() } else { bytes };
        caller.data_mut().pending.push_back(bytes);
        Ok(())
    }
}

pub(crate) fn memory<H>(caller: &mut Caller<'_, State<H>>) -> wasmtime::Result<Memory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(memory)) => Ok(memory),
        _ => Err(Fault::abi("module exports no memory")),
    }
}

/// Guest pointers and lengths are unsigned 32-bit values carried in `i32`.
fn span(ptr: i32, len: i32) -> Range<usize> {
    let start = ptr.cast_unsigned() as usize;
    start..start + len.cast_unsigned() as usize
}

fn capacity(cap: i32) -> usize {
    cap.cast_unsigned() as usize
}

pub(crate) fn read<H>(caller: &Caller<'_, State<H>>, memory: Memory, ptr: i32, len: i32) -> wasmtime::Result<Vec<u8>> {
    memory
        .data(caller)
        .get(span(ptr, len))
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Fault::abi("guest buffer is out of bounds"))
}

pub(crate) fn write<H>(
    caller: &mut Caller<'_, State<H>>,
    memory: Memory,
    ptr: i32,
    bytes: &[u8],
) -> wasmtime::Result<()> {
    memory
        .data_mut(caller)
        .get_mut(span(ptr, 0).start..)
        .and_then(|tail| tail.get_mut(..bytes.len()))
        .ok_or_else(|| Fault::abi("guest buffer is out of bounds"))?
        .copy_from_slice(bytes);
    Ok(())
}

/// A message length as the guest sees it. Anything longer than a 32-bit
/// address space could never be read.
fn length(bytes: &[u8]) -> wasmtime::Result<f64> {
    u32::try_from(bytes.len()).map(f64::from).map_err(|_| Fault::Host("message exceeds 4 GiB".into()).into())
}
