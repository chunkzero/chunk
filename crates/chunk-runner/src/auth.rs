//! The credentials cores present: `runner/v1/<environment>/<MAC>`, signed with the runner's key, so a credential
//! names the one environment its streams act for.

use chunk_service::{same_secret, sign};
use tonic::{Request, Status};

const SCOPE: &str = "runner/v1/";

/// The credential environment `environment`'s core presents to a runner whose key is `key`.
#[must_use]
pub fn credential(key: &[u8], environment: &str) -> String {
    sign(key, &format!("{SCOPE}{environment}"))
}

/// The environment a request's credential names.
/// # Errors
/// Refuses a missing credential and one `key` didn't sign as `UNAUTHENTICATED`.
pub(crate) fn authenticate<T>(key: &[u8], request: &Request<T>) -> Result<String, Status> {
    let presented = request
        .metadata()
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .ok_or_else(|| Status::unauthenticated("missing credential"))?;
    presented
        .rsplit_once('/')
        .and_then(|(scope, _)| scope.strip_prefix(SCOPE))
        .filter(|environment| !environment.is_empty() && same_secret(presented, &credential(key, environment)))
        .map(str::to_owned)
        .ok_or_else(|| Status::unauthenticated("unknown credential"))
}
