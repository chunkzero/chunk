//! The environments' HTTP routes, over plain HTTP/1.1. A request goes to the environment its host names, whose core
//! answers it. Requests and responses are never logged beyond their outcome.

use std::{convert::Infallible, io, sync::Arc, time::Duration};

use chunk_contract::{HttpMatch, match_http};
use chunk_proto::sync::v1::{HttpArguments, HttpHeader, HttpResult};
use http_body_util::{BodyExt, Full, LengthLimitError, Limited};
use hyper::{
    HeaderMap, Request, Response, StatusCode,
    body::{Bytes, Incoming},
    header::{self, HeaderName, HeaderValue},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{sleep, timeout},
};

use super::{Shared, queued};
use crate::WakeReason;

/// Connections at once; the others wait to be accepted.
const MAX_CONNECTIONS: usize = 256;
/// The largest request head.
const HEAD_BYTES: usize = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// The largest request body, as core takes it.
const BODY_BYTES: usize = 128 * 1024;
const BODY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request waits for its environment to wake and link to this gateway.
const WAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Headers that frame a response, which are the gateway's to write.
const FRAMING: [HeaderName; 5] =
    [header::CONNECTION, header::CONTENT_LENGTH, header::TRANSFER_ENCODING, header::TRAILER, header::UPGRADE];

/// Serves `listener` until the gateway drains, then finishes the requests it has.
pub(super) async fn serve(listener: TcpListener, shared: Arc<Shared>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            () = shared.drain.started() => break,
            Some(_) = connections.join_next() => {}
            accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => match accepted {
                Ok((stream, _)) => drop(connections.spawn(connection(stream, shared.clone()))),
                Err(error) => {
                    tracing::warn!(%error, "HTTP accept failed; retrying");
                    sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }
    for (stream, _) in queued(listener) {
        connections.spawn(connection(stream, shared.clone()));
    }
    while connections.join_next().await.is_some() {}
}

async fn connection(stream: TcpStream, shared: Arc<Shared>) {
    let service = service_fn(|request| {
        let shared = &shared;
        async move { Ok::<_, Infallible>(respond(request, shared).await) }
    });
    let connection = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEAD_TIMEOUT)
        .max_buf_size(HEAD_BYTES)
        .serve_connection(TokioIo::new(stream), service);
    tokio::pin!(connection);
    let served = tokio::select! {
        served = &mut connection => served,
        () = shared.drain.started() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = served {
        tracing::debug!(%error, "HTTP connection closed");
    }
}

async fn respond(request: Request<Incoming>, shared: &Shared) -> Response<Full<Bytes>> {
    match answer(request, shared).await {
        Ok(result) => response(result),
        Err(status) => {
            let mut response = Response::new(Full::from(
                serde_json::json!({ "error": status.canonical_reason().unwrap_or_default() }).to_string(),
            ));
            *response.status_mut() = status;
            response.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
            response
        }
    }
}

/// The environment's answer to `request`, or the status the gateway refuses it with.
async fn answer(request: Request<Incoming>, shared: &Shared) -> Result<HttpResult, StatusCode> {
    let (head, body) = request.into_parts();
    let host = match head.uri.host() {
        Some(host) => host,
        None => head.headers.get(header::HOST).and_then(|host| host.to_str().ok()).ok_or(StatusCode::BAD_REQUEST)?,
    };
    let route = shared.tenants.resolve(host).ok_or(StatusCode::NOT_FOUND)?;
    if route.core.is_none() {
        // Core would refuse the rest, so they don't wake it.
        match match_http(&route.sleeping.http, head.method.as_str(), head.uri.path()) {
            HttpMatch::Route { .. } => {}
            HttpMatch::Methods(_) => return Err(StatusCode::METHOD_NOT_ALLOWED),
            HttpMatch::None => return Err(StatusCode::NOT_FOUND),
        }
    }
    let body =
        timeout(BODY_TIMEOUT, Limited::new(body, BODY_BYTES).collect())
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
            .map_err(|error| {
                if error.is::<LengthLimitError>() { StatusCode::PAYLOAD_TOO_LARGE } else { StatusCode::BAD_REQUEST }
            })?
            .to_bytes();
    let arguments = HttpArguments {
        method: head.method.to_string(),
        path: head.uri.path().to_owned(),
        query: head.uri.query().unwrap_or_default().to_owned(),
        headers: headers(&head.headers),
        body: body.into(),
    };

    let tenants = &shared.tenants;
    let entered = tenants.enter(&route).map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let tenant = &entered.tenant;
    let _permit = tenant.admit_http().ok_or(StatusCode::TOO_MANY_REQUESTS)?;
    let unavailable = |error: io::Error| {
        tracing::debug!(%error, environment = %tenant.environment, "HTTP request failed");
        StatusCode::SERVICE_UNAVAILABLE
    };
    let current = timeout(WAKE_TIMEOUT, tenant.current(tenants, Some(WakeReason::Http)))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(unavailable)?
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
    let platform = current.platform();
    tokio::select! {
        result = platform.http(&arguments) => result.map_err(unavailable),
        () = tenant.closed() => Err(StatusCode::SERVICE_UNAVAILABLE),
    }
}

/// `headers` with repeated ones joined, as RFC 9110 allows and cookies need.
fn headers(headers: &HeaderMap) -> Vec<HttpHeader> {
    let joined = |name: &HeaderName| {
        let values: Vec<_> =
            headers.get_all(name).iter().map(|value| String::from_utf8_lossy(value.as_bytes())).collect();
        values.join(if name == header::COOKIE { "; " } else { ", " })
    };
    headers.keys().map(|name| HttpHeader { name: name.to_string(), value: joined(name) }).collect()
}

fn response(result: HttpResult) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::from(result.body));
    *response.status_mut() = u16::try_from(result.status)
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .filter(|status| !status.is_informational())
        .unwrap_or(StatusCode::BAD_GATEWAY);
    for HttpHeader { name, value } in result.headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(name), HeaderValue::try_from(value))
            && !FRAMING.contains(&name)
        {
            response.headers_mut().append(name, value);
        }
    }
    response
}
