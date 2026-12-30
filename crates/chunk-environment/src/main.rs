use std::io;
use tokio_util::sync::CancellationToken;

/// Runs core until SIGINT or SIGTERM, which stop its JVMs too, or until SIGUSR1, which leaves them to the next core on
/// the same state directory.
#[tokio::main]
async fn main() -> io::Result<()> {
    chunk_environment::logging();
    let config = chunk_environment::Config::from_env()?;
    let handed_over = CancellationToken::new();
    #[cfg(unix)]
    let mut requested = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::user_defined1())?;
    chunk_service::run(|stop| async move {
        #[cfg(unix)]
        tokio::spawn({
            let (stop, handed_over) = (stop.clone(), handed_over.clone());
            async move {
                requested.recv().await;
                handed_over.cancel();
                stop.cancel();
            }
        });
        Box::pin(chunk_environment::run(config, stop, handed_over)).await
    })
    .await
}
