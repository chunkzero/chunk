//! Alone in its binary, because it limits the memory of its whole process.
#![cfg(target_os = "linux")]

mod common;

use std::fs;

use chunk_wasm::{Config, Module, Runtime};
use common::{TestHost, in_ms};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};

const SECRET: &[u8; 8] = b"B_SECRET";

/// The bytes that count toward the process's data limit.
fn data_bytes() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let kilobytes = status.lines().find_map(|line| line.strip_prefix("VmData:")?.strip_suffix("kB")).unwrap();
    kilobytes.trim().parse::<u64>().unwrap() * 1024
}

fn load(runtime: &Runtime<TestHost>, guest: &str) -> Module<TestHost> {
    runtime.load(&wat::parse_str(guest).unwrap()).unwrap()
}

async fn call(module: &Module<TestHost>) -> Vec<u8> {
    module.call(TestHost::default(), "f", b"{}", in_ms(5_000)).await.unwrap()
}

/// When the kernel refuses part of a memory grow, the guest can reach pages past the size it was told it has. They
/// must not keep what it writes there for the next guest in its slot.
#[tokio::test]
async fn a_failed_grow_leaves_nothing_for_the_next_guest() {
    if !wasmtime::PoolingAllocationConfig::is_pagemap_scan_available() {
        eprintln!("skipped: this kernel can't report dirty pages, so calls don't share slots");
        return;
    }
    let runtime = Runtime::new(&Config { instances: Some(1), ..Config::default() }).unwrap();
    // Dirties both sides of its data, which splits the slot into mappings the kernel later changes one by one.
    let splits = load(
        &runtime,
        r#"(module
          (import "chunk" "output" (func $output (param i32 i32) (result f64)))
          (memory (export "memory") 64)
          (data (i32.const 2621440) "image")
          (data (i32.const 3211264) "image")
          (func (export "chunk_invoke") (result f64)
            (i32.store (i32.const 1966080) (i32.const 1))
            (i32.store (i32.const 3604480) (i32.const 1))
            (drop (call $output (i32.const 2621440) (i32.const 5)))
            (f64.const 0)))"#,
    );
    // Fails to grow, then writes past the end of its one page and outputs what it reads back.
    let writes = load(
        &runtime,
        r#"(module
          (import "chunk" "output" (func $output (param i32 i32) (result f64)))
          (memory (export "memory") 1)
          (data (i32.const 8) "B_SECRET")
          (func (export "chunk_invoke") (result f64)
            (if (i32.ne (memory.grow (i32.const 400)) (i32.const -1)) (then unreachable))
            (i64.store (i32.const 2700000) (i64.load (i32.const 8)))
            (i64.store (i32.const 0) (i64.load (i32.const 2700000)))
            (drop (call $output (i32.const 0) (i32.const 8)))
            (f64.const 0)))"#,
    );
    // Grows over the same address and outputs what is there.
    let reads = load(
        &runtime,
        r#"(module
          (import "chunk" "output" (func $output (param i32 i32) (result f64)))
          (memory (export "memory") 1)
          (func (export "chunk_invoke") (result f64)
            (if (i32.eq (memory.grow (i32.const 60)) (i32.const -1)) (then unreachable))
            (drop (call $output (i32.const 2700000) (i32.const 8)))
            (f64.const 0)))"#,
    );
    assert_eq!(call(&splits).await, b"image");

    // Room for the first mapping the grow changes, but not for the last.
    let unlimited = getrlimit(Resource::Data);
    setrlimit(Resource::Data, Rlimit { current: Some(data_bytes() + (8 << 20)), ..unlimited }).unwrap();
    let written = call(&writes).await;
    setrlimit(Resource::Data, unlimited).unwrap();

    assert_eq!(written, SECRET, "the grow must fail partway for this test to mean anything");
    assert_eq!(call(&reads).await, [0; 8]);
}
