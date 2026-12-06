//! A locked-down WASI preview 1: no files, sockets, arguments or environment.
//! Output goes to the [`Host`] log sink; time and randomness come from the
//! [`Host`]. Every other preview 1 function returns `ENOSYS`.

use wasmtime::{Caller, FuncType, Linker, Val, ValType};

use crate::{
    Clock, Host, LogStream,
    abi::{memory, read, write},
    call::State,
    error::Fault,
};

pub(crate) const MODULE: &str = "wasi_snapshot_preview1";

pub(crate) const IMPORTS: [&str; 12] = [
    "args_get",
    "args_sizes_get",
    "environ_get",
    "environ_sizes_get",
    "clock_res_get",
    "clock_time_get",
    "random_get",
    "fd_write",
    "fd_fdstat_get",
    "fd_prestat_get",
    "proc_exit",
    "sched_yield",
];

const SUCCESS: i32 = 0;
const BADF: i32 = 8;
const INVAL: i32 = 28;
const NOSYS: i32 = 52;

/// Most bytes one `fd_write` takes; the guest retries the rest, as with any
/// short write.
const MAX_WRITE: usize = 1 << 20;

/// Most iovecs one `fd_write` takes, as in POSIX `IOV_MAX`.
const IOV_MAX: u32 = 1024;

/// Most bytes one `random_get` fills, as in Web Crypto's `getRandomValues`.
const MAX_RANDOM: usize = 1 << 16;

const FILETYPE_CHARACTER_DEVICE: u8 = 2;
const RIGHT_FD_READ: u64 = 1 << 1;
const RIGHT_FD_WRITE: u64 = 1 << 6;

type Result = wasmtime::Result<i32>;

pub(crate) fn add_to_linker<H: Host>(linker: &mut Linker<State<H>>) -> wasmtime::Result<()> {
    linker.func_wrap(MODULE, "proc_exit", |code: i32| -> wasmtime::Result<()> { Err(Fault::Exit(code).into()) })?;
    linker.func_wrap(MODULE, "sched_yield", || SUCCESS)?;
    linker.func_wrap(MODULE, "args_get", |_: i32, _: i32| SUCCESS)?;
    linker.func_wrap(MODULE, "environ_get", |_: i32, _: i32| SUCCESS)?;
    for name in ["args_sizes_get", "environ_sizes_get"] {
        linker.func_wrap(MODULE, name, |mut caller: Caller<'_, State<H>>, count: i32, size: i32| -> Result {
            let memory = memory(&mut caller)?;
            write(&mut caller, memory, count, &0u32.to_le_bytes())?;
            write(&mut caller, memory, size, &0u32.to_le_bytes())?;
            Ok(SUCCESS)
        })?;
    }
    linker.func_wrap(MODULE, "clock_res_get", |mut caller: Caller<'_, State<H>>, id: i32, out: i32| -> Result {
        if clock(id).is_none() {
            return Ok(INVAL);
        }
        let memory = memory(&mut caller)?;
        write(&mut caller, memory, out, &1u64.to_le_bytes())?;
        Ok(SUCCESS)
    })?;
    linker.func_wrap(
        MODULE,
        "clock_time_get",
        |mut caller: Caller<'_, State<H>>, id: i32, _precision: i64, out: i32| -> Result {
            let Some(clock) = clock(id) else {
                return Ok(INVAL);
            };
            let now = caller.data_mut().host.time(clock);
            let memory = memory(&mut caller)?;
            write(&mut caller, memory, out, &now.to_le_bytes())?;
            Ok(SUCCESS)
        },
    )?;
    linker.func_wrap(MODULE, "random_get", |mut caller: Caller<'_, State<H>>, ptr: i32, len: i32| -> Result {
        let start = ptr.cast_unsigned() as usize;
        let len = len.cast_unsigned() as usize;
        if len > MAX_RANDOM {
            return Ok(INVAL);
        }
        let memory = memory(&mut caller)?;
        let (data, state) = memory.data_and_store_mut(&mut caller);
        let bytes = data.get_mut(start..start + len).ok_or_else(|| Fault::abi("guest buffer is out of bounds"))?;
        state.host.random(bytes).map_err(Fault::Host)?;
        Ok(SUCCESS)
    })?;
    add_fds(linker)
}

fn add_fds<H: Host>(linker: &mut Linker<State<H>>) -> wasmtime::Result<()> {
    linker.func_wrap(
        MODULE,
        "fd_write",
        |mut caller: Caller<'_, State<H>>, fd: i32, iovs: i32, iovs_len: i32, written: i32| -> Result {
            let stream = match fd {
                1 => LogStream::Stdout,
                2 => LogStream::Stderr,
                _ => return Ok(BADF),
            };
            let memory = memory(&mut caller)?;
            let count = iovs_len.cast_unsigned();
            if count > IOV_MAX {
                return Ok(INVAL);
            }
            let mut bytes = Vec::new();
            for index in 0..count {
                let at =
                    iovs.cast_unsigned().checked_add(index * 8).ok_or_else(|| Fault::abi("iovec is out of bounds"))?;
                let iov = read(&caller, memory, at.cast_signed(), 8)?;
                let ptr = u32::from_le_bytes([iov[0], iov[1], iov[2], iov[3]]);
                let len = u32::from_le_bytes([iov[4], iov[5], iov[6], iov[7]]);
                let room = u32::try_from(MAX_WRITE - bytes.len()).expect("MAX_WRITE fits u32");
                let len = len.min(room);
                bytes.extend(read(&caller, memory, ptr.cast_signed(), len.cast_signed())?);
                if bytes.len() == MAX_WRITE {
                    break;
                }
            }
            let total = u32::try_from(bytes.len()).map_err(|_| Fault::abi("fd_write exceeds 4 GiB"))?;
            caller.data_mut().host.log(stream, &bytes);
            write(&mut caller, memory, written, &total.to_le_bytes())?;
            Ok(SUCCESS)
        },
    )?;
    linker.func_wrap(MODULE, "fd_fdstat_get", |mut caller: Caller<'_, State<H>>, fd: i32, out: i32| -> Result {
        let rights = match fd {
            0 => RIGHT_FD_READ,
            1 | 2 => RIGHT_FD_WRITE,
            _ => return Ok(BADF),
        };
        let mut stat = [0u8; 24];
        stat[0] = FILETYPE_CHARACTER_DEVICE;
        stat[8..16].copy_from_slice(&rights.to_le_bytes());
        let memory = memory(&mut caller)?;
        write(&mut caller, memory, out, &stat)?;
        Ok(SUCCESS)
    })?;
    // No preopens: libc stops scanning for them at the first EBADF.
    linker.func_wrap(MODULE, "fd_prestat_get", |_: i32, _: i32| BADF)?;
    Ok(())
}

/// Defines `name` as a function that returns `ENOSYS`, for preview 1 imports
/// this shim leaves out. Returns false when `ty` is not an errno function.
pub(crate) fn deny<H: Host>(linker: &mut Linker<State<H>>, name: &str, ty: FuncType) -> wasmtime::Result<bool> {
    if !matches!(ty.results().collect::<Vec<_>>()[..], [ValType::I32]) {
        return Ok(false);
    }
    linker.func_new(MODULE, name, ty, |_, _, results: &mut [Val]| {
        results[0] = Val::I32(NOSYS);
        Ok(())
    })?;
    Ok(true)
}

fn clock(id: i32) -> Option<Clock> {
    match id {
        0 => Some(Clock::Realtime),
        1 => Some(Clock::Monotonic),
        _ => None,
    }
}
