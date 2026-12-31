//! The readiness endpoint: plain HTTP/1.1 on its own address, for a load balancer's or operator's check.

use std::{
    convert::Infallible,
    io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use http_body_util::Full;
use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpListener, task::JoinSet};

/// A check needs one quick request.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(2);
/// Connections beyond this many are closed on arrival, so the listener can't starve player connections.
const MAX_CONNECTIONS: usize = 8;

/// Whether the gateway takes players.
pub(super) type Ready = Arc<dyn Fn() -> bool + Send + Sync>;

/// Answers `GET /ready` on `listener`, `200` while `ready` and `503` otherwise, for as long as it is polled.
/// Dropping it closes the listener and the open connections.
pub(super) async fn serve(listener: TcpListener, ready: Ready) -> Infallible {
    let mut connections = JoinSet::new();
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                while connections.try_join_next().is_some() {}
                if connections.len() >= MAX_CONNECTIONS {
                    continue;
                }
                let ready = ready.clone();
                let service = service_fn(move |request: Request<_>| {
                    let response = respond(&request, ready());
                    async move { Ok::<_, Infallible>(response) }
                });
                let connection =
                    hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                connections.spawn(async move { _ = tokio::time::timeout(CONNECTION_TIMEOUT, connection).await });
            }
            Err(error) => {
                tracing::warn!(%error, "health accept failed; retrying");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Asks the gateway whose health listener is bound to `address`, on this host, whether it is ready.
/// # Errors
/// Reports a gateway that isn't ready or doesn't answer.
pub async fn check(mut address: SocketAddr) -> io::Result<()> {
    if address.ip().is_unspecified() {
        address.set_ip(if address.is_ipv4() { Ipv4Addr::LOCALHOST.into() } else { Ipv6Addr::LOCALHOST.into() });
    }
    let client = reqwest::Client::builder().no_proxy().timeout(CONNECTION_TIMEOUT).build().map_err(io::Error::other)?;
    let response = client.get(format!("http://{address}/ready")).send().await.map_err(io::Error::other)?;
    response.error_for_status().map(drop).map_err(io::Error::other)
}

fn respond<B>(request: &Request<B>, ready: bool) -> Response<Full<Bytes>> {
    let (status, body) = match (request.method(), request.uri().path()) {
        (&Method::GET, "/ready") if ready => (StatusCode::OK, "ready\n"),
        (&Method::GET, "/ready") => (StatusCode::SERVICE_UNAVAILABLE, "not ready\n"),
        _ => (StatusCode::NOT_FOUND, "not found\n"),
    };
    let mut response = Response::new(Full::from(body));
    *response.status_mut() = status;
    response
}
