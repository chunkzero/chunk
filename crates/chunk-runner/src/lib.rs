//! The function runner: runs backend modules for many environments' cores over `chunk.runner.v1`, forwarding every
//! host operation back to the core that invoked it.

mod auth;
mod connections;
mod invocation;
mod modules;
mod outgoing;
mod stream;
mod tenants;

pub use auth::credential;

use std::{io, sync::Arc, time::Duration};

use chunk_proto::runner::v1::runner_server::RunnerServer;
use tokio::{net::TcpListener, sync::Semaphore};
use tokio_util::sync::CancellationToken;

/// The largest message a core sends: a module and its envelope.
const REQUEST_BYTES: usize = chunk_contract::MODULE_BYTES + (64 << 10);
/// How often each side checks the other is alive, and how long it waits for an answer.
const KEEPALIVE: Duration = Duration::from_secs(10);
/// The largest message the runner sends: a host request or an output, and its envelope.
const RESPONSE_BYTES: usize = chunk_contract::MODULE_MESSAGE_BYTES + (64 << 10);
/// HTTP/2 streams one connection may have open at once. A core opens one stream per connection.
const STREAMS_PER_CONNECTION: u32 = 4;

#[derive(Clone, Debug)]
pub struct Config {
    /// Keys the credentials cores present; see [`credential`].
    pub key: Vec<u8>,
    /// Instances that may run at once across every environment. Each may use the module memory limit, so this bounds
    /// the runner's guest memory.
    pub instances: usize,
    /// Instances one environment may run at once, however many streams it opens.
    pub instances_per_environment: usize,
    /// Streams one environment may have open at once.
    pub streams_per_environment: usize,
    /// Invocations one stream may have running or waiting for an instance.
    pub invocations_per_stream: usize,
    /// Bytes of WebAssembly whose compiled modules the runner keeps.
    pub module_cache_bytes: usize,
    /// Modules that may compile at once.
    pub compiles: usize,
    /// Transport connections open at once; one past it is closed as soon as it is accepted.
    pub connections: usize,
    /// How long a connection may go without an authenticated stream, from when it is accepted or its last stream
    /// ends, before it is closed.
    pub idle_connection_timeout: Duration,
}

impl Config {
    /// The defaults for a runner whose credentials `key` signs.
    #[must_use]
    pub fn new(key: Vec<u8>) -> Self {
        Self {
            key,
            instances: 64,
            instances_per_environment: 8,
            streams_per_environment: 4,
            invocations_per_stream: 256,
            module_cache_bytes: 256 << 20,
            compiles: 2,
            connections: 1024,
            idle_connection_timeout: Duration::from_secs(10),
        }
    }
}

/// A runner's shared state: its modules, environments and instance budget.
pub struct Runner {
    shared: Arc<stream::Shared>,
}

impl Runner {
    /// # Errors
    /// Reports a WebAssembly engine that can't start.
    pub fn new(config: Config) -> io::Result<Self> {
        let modules = modules::Modules::new(config.module_cache_bytes, config.compiles)?;
        let shared = stream::Shared {
            modules: Arc::new(modules),
            tenants: tenants::Tenants::new(config.instances_per_environment, config.streams_per_environment),
            instances: Arc::new(Semaphore::new(config.instances)),
            config,
        };
        Ok(Self { shared: Arc::new(shared) })
    }

    /// How many instances are running now.
    #[must_use]
    pub fn running(&self) -> usize {
        self.shared.config.instances - self.shared.instances.available_permits()
    }

    /// Serves cores on `listener` until `stop`, then ends every stream at once, cancelling their invocations.
    /// # Errors
    /// Reports transport errors.
    pub async fn serve(&self, listener: TcpListener, stop: CancellationToken) -> io::Result<()> {
        let config = &self.shared.config;
        let incoming = connections::incoming(listener, config.connections, config.idle_connection_timeout);
        let service = stream::Service { shared: self.shared.clone(), stop: stop.clone() };
        let service = RunnerServer::new(service)
            .max_decoding_message_size(REQUEST_BYTES)
            .max_encoding_message_size(RESPONSE_BYTES);
        tonic::transport::Server::builder()
            .http2_keepalive_interval(Some(KEEPALIVE))
            .http2_keepalive_timeout(Some(KEEPALIVE))
            .max_concurrent_streams(STREAMS_PER_CONNECTION)
            .add_service(service)
            .serve_with_incoming_shutdown(incoming, stop.cancelled_owned())
            .await
            .map_err(io::Error::other)
    }
}

#[cfg(test)]
mod tests;
