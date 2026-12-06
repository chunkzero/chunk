mod common;

use chunk_wasm::{Config, Error, LogStream, Runtime};
use common::{TestHost, in_ms, load};

/// Writes, from offset 0: realtime clock (u64), 8 random bytes, then the
/// errnos of `fd_prestat_get(3)` and `path_open` and the environment count
/// (u32 each), prints "hello" to stdout, and outputs those 28 bytes.
const PROBE: &str = r#"
(module
  (import "wasi_snapshot_preview1" "clock_time_get" (func $clock (param i32 i64 i32) (result i32)))
  (import "wasi_snapshot_preview1" "random_get" (func $random (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_prestat_get" (func $prestat (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "path_open"
    (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "environ_sizes_get" (func $environ (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (import "chunk" "output" (func $output (param i32 i32) (result f64)))
  (memory (export "memory") 1)
  (data (i32.const 200) "etc/passwd")
  (data (i32.const 300) "hello")
  (func (export "chunk_invoke") (result f64)
    (drop (call $clock (i32.const 0) (i64.const 1) (i32.const 0)))
    (drop (call $random (i32.const 8) (i32.const 8)))
    (i32.store (i32.const 16) (call $prestat (i32.const 3) (i32.const 100)))
    (i32.store (i32.const 20)
      (call $open (i32.const 3) (i32.const 0) (i32.const 200) (i32.const 10) (i32.const 0)
                  (i64.const -1) (i64.const -1) (i32.const 0) (i32.const 100)))
    (drop (call $environ (i32.const 24) (i32.const 120)))
    (i32.store (i32.const 400) (i32.const 300))
    (i32.store (i32.const 404) (i32.const 5))
    (drop (call $write (i32.const 1) (i32.const 400) (i32.const 1) (i32.const 120)))
    (drop (call $output (i32.const 0) (i32.const 28)))
    (f64.const 0)))
"#;

#[tokio::test]
async fn wasi_is_denied_except_for_host_controlled_sources() {
    let (_runtime, module) = load(&Config::default(), PROBE);
    let host = TestHost::default();
    let out = module.call(host.clone(), "probe", b"{}", in_ms(1_000)).await.unwrap();

    assert_eq!(out[0..8], 1_234u64.to_le_bytes(), "clock comes from the host");
    assert_eq!(out[8..16], [7; 8], "randomness comes from the host");
    assert_eq!(out[16..20], 8u32.to_le_bytes(), "no preopens: EBADF");
    assert_eq!(out[20..24], 52u32.to_le_bytes(), "no filesystem: ENOSYS");
    assert_eq!(out[24..28], 0u32.to_le_bytes(), "no environment");
    assert_eq!(*host.logs.lock().unwrap(), [(LogStream::Stdout, b"hello".to_vec())]);
}

/// Calls `fd_write(1, 0, 1025, 0)` and outputs the 4-byte errno.
const TOO_MANY_IOVECS: &str = r#"
(module
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (import "chunk" "output" (func $output (param i32 i32) (result f64)))
  (memory (export "memory") 1)
  (func (export "chunk_invoke") (result f64)
    (i32.store (i32.const 16) (call $write (i32.const 1) (i32.const 0) (i32.const 1025) (i32.const 8)))
    (drop (call $output (i32.const 16) (i32.const 4)))
    (f64.const 0)))
"#;

#[tokio::test]
async fn fd_write_rejects_more_iovecs_than_iov_max() {
    let (_runtime, module) = load(&Config::default(), TOO_MANY_IOVECS);
    let host = TestHost::default();
    let out = module.call(host.clone(), "write", b"{}", in_ms(1_000)).await.unwrap();
    assert_eq!(out, 28u32.to_le_bytes(), "EINVAL");
    assert!(host.logs.lock().unwrap().is_empty());
}

/// Calls `random_get(0, 65537)` and outputs the 4-byte errno.
const TOO_MUCH_RANDOM: &str = r#"
(module
  (import "wasi_snapshot_preview1" "random_get" (func $random (param i32 i32) (result i32)))
  (import "chunk" "output" (func $output (param i32 i32) (result f64)))
  (memory (export "memory") 2)
  (func (export "chunk_invoke") (result f64)
    (i32.store (i32.const 0) (call $random (i32.const 4) (i32.const 65537)))
    (drop (call $output (i32.const 0) (i32.const 4)))
    (f64.const 0)))
"#;

#[tokio::test]
async fn random_get_rejects_more_than_64_kib() {
    let (_runtime, module) = load(&Config::default(), TOO_MUCH_RANDOM);
    let out = module.call(TestHost::default(), "random", b"{}", in_ms(1_000)).await.unwrap();
    assert_eq!(out, 28u32.to_le_bytes(), "EINVAL");
}

#[test]
fn an_unsupported_function_imported_twice_links() {
    let runtime = Runtime::<TestHost>::new(&Config::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module (import "wasi_snapshot_preview1" "fd_close" (func (param i32) (result i32)))
             (import "wasi_snapshot_preview1" "fd_close" (func (param i32) (result i32)))
             (memory (export "memory") 1)
             (func (export "chunk_invoke") (result f64) (f64.const 0)))"#,
    )
    .unwrap();
    runtime.load(&wasm).unwrap();
}

#[test]
fn imports_outside_the_abi_are_rejected() {
    let runtime = Runtime::<TestHost>::new(&Config::default()).unwrap();
    let wasm = wat::parse_str(
        r#"(module (import "env" "socket" (func (result i32)))
             (memory (export "memory") 1)
             (func (export "chunk_invoke") (result f64) (f64.const 0)))"#,
    )
    .unwrap();
    assert!(matches!(runtime.load(&wasm), Err(Error::Abi(_))));
}
