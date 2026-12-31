//! `chunk:http`: answers an HTTP request with a route of the current release.

use super::{Class, Principal, SyncService, decode, errors};
use chunk_backend::{DeploymentId, HttpRequest};
use chunk_proto::sync::v1::{CallRequest, Error, HttpArguments, HttpHeader, HttpResult, error::Code};

pub(super) async fn call(
    service: &SyncService,
    principal: &Principal,
    request: &CallRequest,
) -> Result<HttpResult, Error> {
    if !matches!(principal.class, Class::Gateway { .. }) {
        return Err(errors::denied("only a gateway forwards HTTP requests"));
    }
    if !request.operation_id.is_empty() || !request.deployment.is_empty() || request.caller.is_some() {
        return Err(errors::invalid("chunk:http takes no operation ID, deployment or caller"));
    }
    let HttpArguments { method, path, query, headers, body } = decode(&request.arguments)?;
    let Some(current) = service.control.current_release().map_err(|failure| errors::control(&failure))? else {
        return Ok(HttpResult { status: 503, ..HttpResult::default() });
    };
    let deployment = DeploymentId::new(&current).map_err(|_| errors::invalid("invalid deployment"))?;
    let headers = headers.into_iter().map(|header| (header.name, header.value)).collect();
    let backend = service.app.backend().clone();
    // Its own task, so a client that hangs up doesn't stop a route halfway.
    let answer =
        tokio::spawn(async move { backend.http(deployment, HttpRequest { method, path, query, headers, body }).await });
    let response = answer.await.map_err(|_| errors::error(Code::OutcomeUnknown, "the route's task failed"))?;
    Ok(HttpResult {
        status: response.status.into(),
        headers: response.headers.into_iter().map(|(name, value)| HttpHeader { name, value }).collect(),
        body: response.body.into_bytes(),
    })
}
