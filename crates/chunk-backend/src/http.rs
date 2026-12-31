//! Requests to the environment's HTTP routes, each an action of the deployment that answers it.

use std::time::Duration;

use chunk_contract::{HttpMatch, http_function, match_http};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Backend, Call, Error, Result, engine::DeploymentId};

/// The largest request body.
pub const MAX_HTTP_BODY: usize = 128 * 1024;
/// How long a request waits while as many run as may at once.
const QUEUE_WAIT: Duration = Duration::from_secs(5);

/// A request as a gateway received it.
#[derive(Clone, Debug, Default)]
pub struct HttpRequest {
    pub method: String,
    /// The path as sent, percent escapes included.
    pub path: String,
    pub query: String,
    /// Header names are lowercase.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    /// An answer of chunk's own rather than a route's.
    fn refusal(status: u16, message: &str) -> Self {
        let content_type = ("content-type".into(), "application/json".into());
        Self { status, headers: vec![content_type], body: json!({"error": message}).to_string() }
    }
}

/// A route's answer, as the SDK returns it.
#[derive(Deserialize)]
struct Answer {
    status: u16,
    headers: Vec<Pair>,
    body: String,
}

#[derive(Serialize, Deserialize)]
struct Pair {
    name: String,
    value: String,
}

fn pairs<N: Into<String>, V: Into<String>>(pairs: impl IntoIterator<Item = (N, V)>) -> Vec<Pair> {
    pairs.into_iter().map(|(name, value)| Pair { name: name.into(), value: value.into() }).collect()
}

impl Backend {
    /// Answers `request` with the route of `deployment` it matches. Every failure is an answer too: what a route threw
    /// is logged under its name, and the client learns only that it failed. Dropping this stops the route.
    pub async fn http(&self, deployment: DeploymentId, request: HttpRequest) -> HttpResponse {
        let contract = match self.contract(deployment.clone()).await {
            Ok(contract) => contract,
            Err(error) => return unavailable(&error),
        };
        let (name, params) = match match_http(&contract.contracts.http, &request.method, &request.path) {
            HttpMatch::Route { name, params } => (name, params),
            HttpMatch::Methods(methods) => {
                let mut refusal = HttpResponse::refusal(405, "Method not allowed");
                let allow = methods.iter().map(|method| method.as_str()).collect::<Vec<_>>().join(", ");
                refusal.headers.push(("allow".into(), allow));
                return refusal;
            }
            HttpMatch::None => return HttpResponse::refusal(404, "Not found"),
        };
        let Ok(body) = String::from_utf8(request.body) else {
            return HttpResponse::refusal(400, "The request body must be UTF-8");
        };
        if body.len() > MAX_HTTP_BODY {
            return HttpResponse::refusal(413, "The request body is too large");
        }
        let arguments = json!({
            "method": request.method,
            "path": request.path,
            "params": pairs(params),
            "query": pairs(form_urlencoded::parse(request.query.as_bytes())),
            "headers": pairs(request.headers),
            "body": body,
        });
        let function = http_function(name);
        let call = Call { deployment, function, arguments: arguments.into(), caller: json!({"kind": "http"}).into() };
        match self.run_http(call).await {
            Ok(answer) => HttpResponse {
                status: answer.status,
                headers: answer.headers.into_iter().map(|header| (header.name, header.value)).collect(),
                body: answer.body,
            },
            Err(Error::Invalid("input limit")) => HttpResponse::refusal(413, "The request is too large"),
            Err(error) if refused(&error) => unavailable(&error),
            Err(error) => {
                console!("error", route = name, message = error.to_string());
                HttpResponse::refusal(500, "Internal error")
            }
        }
    }

    async fn run_http(&self, call: Call) -> Result<Answer> {
        let _permit = tokio::time::timeout(QUEUE_WAIT, self.http_permit()).await.map_err(|_| Error::Busy)??;
        let id = self.allocate_action_id().await?;
        let outcome = self.start_http(id, call).await?.outcome().await?;
        Ok(serde_json::from_str(&outcome)?)
    }
}

/// Whether the backend refused a request before its route ran.
fn refused(error: &Error) -> bool {
    matches!(
        error,
        Error::Busy | Error::Overloaded(_) | Error::Retired | Error::NotReady | Error::Unknown | Error::Closed
    )
}

fn unavailable(error: &Error) -> HttpResponse {
    tracing::debug!(%error, "HTTP request refused");
    let mut refusal = HttpResponse::refusal(503, "Temporarily unavailable");
    refusal.headers.push(("retry-after".into(), "5".into()));
    refusal
}
