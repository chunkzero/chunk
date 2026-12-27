use std::{io, net::SocketAddr};

use chunk_service::{optional, required};

/// Compiling a backend allocates and frees hundreds of megabytes, most of which glibc keeps. jemalloc's background
/// threads return it. Only x86-64 has one page size: on Arm, jemalloc aborts when the kernel's pages are larger than the
/// build machine's.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Reads `CHUNK_RUNNER_KEY` (the key core credentials are signed with), `CHUNK_RUNNER_BIND`, and the optional limits
/// `CHUNK_RUNNER_INSTANCES`, `CHUNK_RUNNER_INSTANCES_PER_ENVIRONMENT`, `CHUNK_RUNNER_RUNNING`,
/// `CHUNK_RUNNER_STREAMS_PER_ENVIRONMENT`,
/// `CHUNK_RUNNER_INVOCATIONS_PER_STREAM`, `CHUNK_RUNNER_MODULE_CACHE_BYTES` and `CHUNK_RUNNER_CONNECTIONS`.
fn main() -> io::Result<()> {
    chunk_service::logging();
    let key: String = required("CHUNK_RUNNER_KEY")?;
    let bind: SocketAddr = optional("CHUNK_RUNNER_BIND")?.unwrap_or(([0, 0, 0, 0], 25570).into());
    let mut config = chunk_runner::Config::new(key.into_bytes());
    if let Some(instances) = optional("CHUNK_RUNNER_INSTANCES")? {
        config.instances = instances;
    }
    if let Some(instances) = optional("CHUNK_RUNNER_INSTANCES_PER_ENVIRONMENT")? {
        config.instances_per_environment = instances;
    }
    if let Some(running) = optional("CHUNK_RUNNER_RUNNING")? {
        config.running = running;
    }
    if let Some(streams) = optional("CHUNK_RUNNER_STREAMS_PER_ENVIRONMENT")? {
        config.streams_per_environment = streams;
    }
    if let Some(invocations) = optional("CHUNK_RUNNER_INVOCATIONS_PER_STREAM")? {
        config.invocations_per_stream = invocations;
    }
    if let Some(bytes) = optional("CHUNK_RUNNER_MODULE_CACHE_BYTES")? {
        config.module_cache_bytes = bytes;
    }
    if let Some(connections) = optional("CHUNK_RUNNER_CONNECTIONS")? {
        config.connections = connections;
    }
    let runtime = chunk_runner::runtime(&config)?;
    let runner = chunk_runner::Runner::new(config)?;
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        tracing::info!(%bind, "function runner serving");
        chunk_service::run(|stop| async move { runner.serve(listener, stop).await }).await
    })
}
