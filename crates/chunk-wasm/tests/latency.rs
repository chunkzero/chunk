//! Rough per-call timings. Run with
//! `cargo test -p chunk-wasm --release --test latency -- --ignored --nocapture`.

mod common;

use std::time::{Duration, Instant};

use chunk_wasm::{Config, Module, Pooling};
use common::{PROXY, TestHost, in_ms, load};

const CALLS: usize = 20_000;

async fn measure(module: &Module<TestHost>, function: &str) -> (Duration, Duration) {
    let mut samples = Vec::with_capacity(CALLS);
    for i in 0..CALLS + CALLS / 10 {
        let start = Instant::now();
        let reply = module.call(TestHost::default(), function, b"{}", in_ms(1_000)).await;
        if i >= CALLS / 10 {
            samples.push(start.elapsed());
        }
        reply.expect("call");
    }
    samples.sort();
    (samples[CALLS / 2], samples[CALLS * 99 / 100])
}

#[tokio::test]
#[ignore = "timing report, not a check"]
async fn call_latency() {
    for (label, pooling) in [("on-demand", None), ("pooling", Some(Pooling { max_instances: 16 }))] {
        let config = Config { pooling, ..Config::default() };
        let (_runtime, module) = load(&config, PROXY);
        for (function, shape) in [("=", "no host call"), ("yield", "one parked host call")] {
            let (p50, p99) = measure(&module, function).await;
            println!("{label:9} {shape:20} p50 {p50:>9.2?} p99 {p99:>9.2?}");
        }
    }
}
