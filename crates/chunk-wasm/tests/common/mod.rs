#![allow(dead_code, reason = "each test binary uses part of this module")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use chunk_wasm::{Clock, Config, Host, HostError, LogStream, Module, Runtime};
use tokio::sync::Semaphore;

/// Reads the function name and args, calls the host op named by the function
/// with the args as its request, and outputs the reply. A reply that does not
/// fit the 1 KiB buffer is read again into a larger one. Function names
/// starting with `=` output the args without a host call; names starting
/// with `!` dirty the instance and trap.
pub const PROXY: &str = r#"
(module
  (import "chunk" "call" (func $call (param i32 i32 i32 i32 i32 i32) (result f64)))
  (import "chunk" "read" (func $read (param i32 i32) (result f64)))
  (import "chunk" "output" (func $output (param i32 i32) (result f64)))
  (memory (export "memory") 4)
  (global $initialized (mut i32) (i32.const 0))
  (global $dirty (mut i32) (i32.const 0))
  (func (export "_initialize") (global.set $initialized (i32.const 1)))
  (func (export "chunk_invoke") (result f64)
    (local $name i32) (local $args i32) (local $reply f64) (local $len i32) (local $status f64)
    (if (i32.eqz (global.get $initialized)) (then unreachable))
    (if (global.get $dirty) (then unreachable))
    (local.set $name (i32.trunc_f64_u (call $read (i32.const 0) (i32.const 256))))
    (local.set $args (i32.trunc_f64_u (call $read (i32.const 256) (i32.const 768))))
    (if (i32.eq (i32.load8_u (i32.const 0)) (i32.const 33))
      (then (global.set $dirty (i32.const 1)) unreachable))
    (if (i32.eq (i32.load8_u (i32.const 0)) (i32.const 61))
      (then
        (drop (call $output (i32.const 256) (local.get $args)))
        (return (f64.const 0))))
    (local.set $reply
      (call $call (i32.const 0) (local.get $name) (i32.const 256) (local.get $args)
                  (i32.const 1024) (i32.const 1024)))
    (if (f64.lt (local.get $reply) (f64.const 0))
      (then
        (local.set $status (f64.const 1))
        (local.set $reply (f64.sub (f64.neg (local.get $reply)) (f64.const 1)))))
    (local.set $len (i32.trunc_f64_u (local.get $reply)))
    (if (i32.gt_u (local.get $len) (i32.const 1024))
      (then
        (drop (call $read (i32.const 4096) (local.get $len)))
        (drop (call $output (i32.const 4096) (local.get $len))))
      (else (drop (call $output (i32.const 1024) (local.get $len)))))
    (local.get $status)))
"#;

pub type Log = (LogStream, Vec<u8>);

#[derive(Clone)]
pub struct TestHost {
    pub logs: Arc<Mutex<Vec<Log>>>,
    pub parked: Arc<AtomicUsize>,
    pub gate: Arc<Semaphore>,
}

impl Default for TestHost {
    fn default() -> Self {
        Self { logs: Arc::default(), parked: Arc::default(), gate: Arc::new(Semaphore::new(0)) }
    }
}

impl Host for TestHost {
    async fn call(&mut self, op: &str, request: &[u8], _max_reply: usize) -> Result<Vec<u8>, HostError> {
        match op {
            "echo" => {
                tokio::time::sleep(Duration::from_millis(1)).await;
                Ok([b"echo:", request].concat())
            }
            "yield" => {
                tokio::task::yield_now().await;
                Ok(request.to_vec())
            }
            "gate" => {
                self.parked.fetch_add(1, Ordering::SeqCst);
                self.gate.acquire().await.expect("gate open").forget();
                Ok(b"open".to_vec())
            }
            "big" => Ok(vec![b'x'; 100_000]),
            "stall" => {
                std::thread::sleep(Duration::from_millis(100));
                Ok(request.to_vec())
            }
            "hang" => std::future::pending().await,
            "reject" => Err(HostError::Reject(b"nope".to_vec())),
            _ => Err(HostError::Fatal(format!("unknown op {op}"))),
        }
    }

    fn log(&mut self, stream: LogStream, bytes: &[u8]) {
        self.logs.lock().unwrap().push((stream, bytes.to_vec()));
    }

    fn time(&mut self, clock: Clock) -> u64 {
        match clock {
            Clock::Realtime => 1_234,
            Clock::Monotonic => 5_678,
        }
    }

    fn random(&mut self, bytes: &mut [u8]) -> Result<(), String> {
        bytes.fill(7);
        Ok(())
    }
}

pub fn load(config: &Config, wat: &str) -> (Runtime<TestHost>, Module<TestHost>) {
    let runtime = Runtime::new(config).expect("runtime");
    let module = runtime.load(&wat::parse_str(wat).expect("wat")).expect("module");
    (runtime, module)
}

pub fn in_ms(ms: u64) -> Instant {
    Instant::now() + Duration::from_millis(ms)
}
