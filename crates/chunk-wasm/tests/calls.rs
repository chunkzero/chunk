mod common;

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use chunk_wasm::{CallError, Config};
use common::{PROXY, TestHost, in_ms, load};

#[tokio::test]
async fn host_calls_park_the_guest_and_return_replies() {
    let (_runtime, module) = load(&Config::default(), PROXY);
    let host = TestHost::default();

    let reply = module.call(host.clone(), "echo", br#"{"a":1}"#, in_ms(1_000)).await;
    assert_eq!(reply.unwrap(), br#"echo:{"a":1}"#);

    let reply = module.call(host.clone(), "reject", b"{}", in_ms(1_000)).await;
    assert!(matches!(reply, Err(CallError::Failed(body)) if body == b"nope"));

    let reply = module.call(host, "missing", b"{}", in_ms(1_000)).await;
    assert!(matches!(reply, Err(CallError::Host(_))), "{reply:?}");
}

#[tokio::test]
async fn replies_larger_than_the_buffer_are_read_in_a_second_step() {
    let (_runtime, module) = load(&Config::default(), PROXY);
    let reply = module.call(TestHost::default(), "big", b"{}", in_ms(1_000)).await;
    assert_eq!(reply.unwrap(), vec![b'x'; 100_000]);
}

#[tokio::test]
async fn a_reply_over_the_message_limit_fails_the_call() {
    let config = Config { max_message_bytes: 4096, ..Config::default() };
    let (_runtime, module) = load(&config, PROXY);
    let result = module.call(TestHost::default(), "big", b"{}", in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::MessageTooLarge)), "{result:?}");
}

#[tokio::test]
async fn arguments_over_the_message_limit_fail_the_call() {
    let config = Config { max_message_bytes: 4096, ..Config::default() };
    let (_runtime, module) = load(&config, PROXY);
    let result = module.call(TestHost::default(), "echo", &[b'x'; 5000], in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::MessageTooLarge)), "{result:?}");
}

#[tokio::test]
async fn a_reply_that_arrives_after_the_deadline_fails_the_call() {
    let (_runtime, module) = load(&Config::default(), PROXY);
    let result = module.call(TestHost::default(), "stall", b"{}", in_ms(30)).await;
    assert!(matches!(result, Err(CallError::Deadline)), "{result:?}");
}

#[tokio::test]
async fn a_busy_guest_fails_at_its_deadline() {
    let busy = r#"(module (memory (export "memory") 1)
      (func (export "chunk_invoke") (result f64) (loop $spin (br $spin)) (f64.const 0)))"#;
    let (_runtime, module) = load(&Config::default(), busy);
    let start = Instant::now();
    let result = module.call(TestHost::default(), "spin", b"{}", in_ms(100)).await;
    assert!(matches!(result, Err(CallError::Deadline)), "{result:?}");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn a_guest_parked_on_a_host_future_fails_at_its_deadline() {
    let (_runtime, module) = load(&Config::default(), PROXY);
    let start = Instant::now();
    let result = module.call(TestHost::default(), "hang", b"{}", in_ms(100)).await;
    assert!(matches!(result, Err(CallError::Deadline)), "{result:?}");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn memory_beyond_the_limit_fails_the_call() {
    let config = Config { max_memory: 1 << 20, ..Config::default() };
    let grow = r#"(module (memory (export "memory") 1)
      (func (export "chunk_invoke") (result f64)
        (drop (memory.grow (i32.const 100))) (f64.const 0)))"#;
    let (_runtime, module) = load(&config, grow);
    let result = module.call(TestHost::default(), "grow", b"{}", in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::OutOfMemory)), "{result:?}");

    let large = r#"(module (memory (export "memory") 32)
      (func (export "chunk_invoke") (result f64) (f64.const 0)))"#;
    let (_runtime, module) = load(&config, large);
    let result = module.call(TestHost::default(), "large", b"{}", in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::OutOfMemory)), "{result:?}");
}

#[tokio::test]
async fn chunk_init_runs_before_invoke_and_panic_traps_the_call() {
    let guest = r#"(module
      (import "chunk" "output" (func $output (param i32 i32) (result f64)))
      (import "chunk" "panic" (func $panic (param i32 i32)))
      (memory (export "memory") 1)
      (data (i32.const 0) "ready")
      (global $init (mut i32) (i32.const 0))
      (func (export "chunk_init") (global.set $init (i32.const 1)))
      (func (export "chunk_invoke") (result f64)
        (if (i32.eqz (global.get $init)) (then (call $panic (i32.const 0) (i32.const 5))))
        (drop (call $output (i32.const 0) (i32.const 5)))
        (call $panic (i32.const 0) (i32.const 5))
        (f64.const 0)))"#;
    let (_runtime, module) = load(&Config::default(), guest);
    let result = module.call(TestHost::default(), "f", b"{}", in_ms(1_000)).await;
    assert!(matches!(&result, Err(CallError::Trap(message)) if message == "ready"), "{result:?}");
}

#[tokio::test]
async fn chunk_init_can_call_the_host_before_the_call_reads_its_inputs() {
    let guest = r#"(module
      (import "chunk" "call" (func $call (param i32 i32 i32 i32 i32 i32) (result f64)))
      (import "chunk" "read" (func $read (param i32 i32) (result f64)))
      (import "chunk" "output" (func $output (param i32 i32) (result f64)))
      (memory (export "memory") 1)
      (data (i32.const 0) "echo")
      (data (i32.const 8) "hi")
      (global $len (mut i32) (i32.const 0))
      (func (export "chunk_init")
        (global.set $len (i32.trunc_f64_u
          (call $call (i32.const 0) (i32.const 4) (i32.const 8) (i32.const 2) (i32.const 64) (i32.const 64)))))
      (func (export "chunk_invoke") (result f64)
        (drop (call $read (i32.const 256) (i32.const 256)))
        (drop (call $read (i32.const 512) (i32.const 256)))
        (drop (call $output (i32.const 64) (global.get $len)))
        (f64.const 0)))"#;
    let (_runtime, module) = load(&Config::default(), guest);
    let reply = module.call(TestHost::default(), "f", b"{}", in_ms(1_000)).await;
    assert_eq!(reply.unwrap(), b"echo:hi");
}

#[tokio::test]
async fn a_trap_fails_only_its_own_call() {
    let (_runtime, module) = load(&Config::default(), PROXY);
    let result = module.call(TestHost::default(), "!", b"{}", in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::Trap(_))), "{result:?}");
    let reply = module.call(TestHost::default(), "=", b"[1]", in_ms(1_000)).await;
    assert_eq!(reply.unwrap(), b"[1]");
}

#[tokio::test]
async fn many_calls_park_on_one_thread() {
    const CALLS: usize = 500;
    let (_runtime, module) = load(&Config::default(), PROXY);
    let host = TestHost::default();
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..CALLS {
        let (module, host) = (module.clone(), host.clone());
        calls.spawn(async move { module.call(host, "gate", b"{}", in_ms(10_000)).await });
    }
    while host.parked.load(Ordering::SeqCst) < CALLS {
        tokio::task::yield_now().await;
    }
    host.gate.add_permits(CALLS);
    for reply in calls.join_all().await {
        assert_eq!(reply.unwrap(), b"open");
    }
}

#[tokio::test]
async fn describe_runs_the_describe_export_without_inputs() {
    let guest = r#"(module
      (import "chunk" "output" (func $output (param i32 i32) (result f64)))
      (memory (export "memory") 1)
      (data (i32.const 0) "{\"tables\":{}}")
      (func (export "chunk_invoke") (result f64) (f64.const 1))
      (func (export "chunk_describe") (result f64) (drop (call $output (i32.const 0) (i32.const 13))) (f64.const 0)))"#;
    let (_runtime, module) = load(&Config::default(), guest);
    assert_eq!(module.describe(TestHost::default(), in_ms(1_000)).await.unwrap(), br#"{"tables":{}}"#);

    let (_runtime, module) = load(&Config::default(), PROXY);
    let result = module.describe(TestHost::default(), in_ms(1_000)).await;
    assert!(matches!(result, Err(CallError::Abi(_))), "{result:?}");
}

#[tokio::test]
async fn a_reused_slot_starts_as_a_fresh_instance() {
    // Traps unless its data, zeroed memory, table and size are as declared, then changes all of them.
    let guest = r#"(module
      (import "chunk" "output" (func $output (param i32 i32) (result f64)))
      (memory (export "memory") 64)
      (table $table 2 funcref)
      (data (i32.const 65536) "ready")
      (func $zero (param $at i32) (param $end i32)
        (loop $next
          (if (i64.ne (i64.load (local.get $at)) (i64.const 0)) (then unreachable))
          (br_if $next (i32.lt_u (local.tee $at (i32.add (local.get $at) (i32.const 8))) (local.get $end)))))
      (func $dirty (export "dirty"))
      (func (export "chunk_invoke") (result f64)
        (call $zero (i32.const 0) (i32.const 65536))
        (call $zero (i32.const 65544) (i32.const 4194304))
        (if (i32.ne (memory.size) (i32.const 64)) (then unreachable))
        (if (i32.ne (table.size $table) (i32.const 2)) (then unreachable))
        (if (i32.eqz (ref.is_null (table.get $table (i32.const 1)))) (then unreachable))
        (drop (call $output (i32.const 65536) (i32.const 5)))
        (memory.fill (i32.const 0) (i32.const 255) (i32.const 4194304))
        (table.set $table (i32.const 1) (ref.func $dirty))
        (drop (table.grow $table (ref.func $dirty) (i32.const 1000)))
        (memory.fill (i32.const 4194304) (i32.const 255) (i32.mul (memory.grow (i32.const 8)) (i32.const 8192)))
        (f64.const 0)))"#;
    let config = Config { instances: Some(1), ..Config::default() };
    let (_runtime, module) = load(&config, guest);
    for _ in 0..3 {
        let output = module.call(TestHost::default(), "f", b"{}", in_ms(5_000)).await;
        assert_eq!(output.unwrap(), b"ready");
    }
}
