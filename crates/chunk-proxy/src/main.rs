use std::{convert::Infallible, io};

use chunk_proxy::Drain;

/// Serves as a gateway, or with `ready`, exits successfully only if the gateway at `CHUNK_HEALTH_BIND` is ready.
#[tokio::main]
async fn main() -> io::Result<()> {
    match std::env::args().nth(1).as_deref() {
        None => {}
        Some("ready") => return chunk_proxy::gateway::check(chunk_service::required("CHUNK_HEALTH_BIND")?).await,
        Some(_) => return Err(io::Error::other("usage: chunk-gateway [ready]")),
    }
    chunk_service::logging();
    let config = chunk_proxy::gateway::Config::from_env()?;
    let gateway = chunk_proxy::gateway::Gateway::bind(config).await?;
    let drain = gateway.drain();
    tokio::select! {
        served = gateway.run() => served,
        failed = signals(&drain) => failed.map(|never| match never {}),
    }
}

/// Drains on SIGTERM, and hands every player off at once on a second one or on SIGINT.
#[cfg(unix)]
async fn signals(drain: &Drain) -> io::Result<Infallible> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    loop {
        tokio::select! {
            _ = interrupt.recv() => drain.hand_off_now(),
            _ = terminate.recv() => if drain.ready() { drain.start() } else { drain.hand_off_now() },
        }
    }
}

#[cfg(not(unix))]
async fn signals(drain: &Drain) -> io::Result<Infallible> {
    loop {
        tokio::signal::ctrl_c().await?;
        drain.hand_off_now();
    }
}
