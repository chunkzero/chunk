use std::io;

#[tokio::main]
async fn main() -> io::Result<()> {
    chunk_service::logging();
    let config = chunk_proxy::gateway::Config::from_env()?;
    let gateway = chunk_proxy::gateway::Gateway::bind(config).await?;
    chunk_service::run(|stop| gateway.run(stop)).await
}
