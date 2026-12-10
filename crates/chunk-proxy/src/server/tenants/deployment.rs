//! Following core's `deployment` topic, which names the deployment new logins route with.

use std::{io, time::Duration};

use chunk_proto::sync::v1::{GatewayDeployment, SubscribeRequest, Update, entry::State, error::Code};
use prost::Message;

use crate::server::{platform::Platform, transport::invalid_data};

const RESUBSCRIBE: Duration = Duration::from_secs(1);

/// Follows the topic, subscribing again after interruptions, and passes each deployment it names to `deployed`.
/// Returns once core ends the topic for good, rejects the gateway's credential, or sends what can't be read.
pub(super) async fn follow(platform: &Platform, deployed: impl Fn(String)) -> io::Result<()> {
    let mut current = String::new();
    loop {
        let request = SubscribeRequest { topic: "deployment".into(), ..SubscribeRequest::default() };
        let mut updates = match platform.subscribe(request).await {
            Ok(updates) => updates,
            Err(error) if status(&error).is_some_and(|status| status.code() == tonic::Code::Unauthenticated) => {
                return Err(io::Error::other("core rejected the gateway credential"));
            }
            Err(error) => {
                tracing::debug!(%error, "deployment topic unavailable");
                tokio::time::sleep(RESUBSCRIBE).await;
                continue;
            }
        };
        loop {
            let update = match updates.message().await {
                Ok(Some(update)) => update,
                Ok(None) => break,
                Err(status) => {
                    tracing::debug!(%status, "deployment topic interrupted");
                    break;
                }
            };
            if let Some(error) = &update.error {
                match error.code() {
                    Code::Stopped => return Ok(()),
                    Code::Unavailable => break,
                    _ => return Err(io::Error::other(format!("deployment topic failed: {}", error.message))),
                }
            }
            if let Some(deployment) = deployment(&update)?
                && deployment != current
            {
                tracing::info!(%deployment, "routing logins");
                current.clone_from(&deployment);
                deployed(deployment);
            }
        }
        tokio::time::sleep(RESUBSCRIBE).await;
    }
}

/// The deployment a snapshot names, or `None` for an empty one or an update that isn't a snapshot. The topic's one
/// entry always fits in one update.
fn deployment(update: &Update) -> io::Result<Option<String>> {
    if !update.snapshot {
        return Ok(None);
    }
    let current = update.upserts.iter().find(|entry| entry.key == "current").and_then(|entry| entry.state.as_ref());
    let Some(State::Value(value)) = current else { return Ok(None) };
    let deployment = GatewayDeployment::decode(&value[..]).map_err(invalid_data)?.deployment;
    Ok(Some(deployment).filter(|deployment| !deployment.is_empty()))
}

fn status(error: &io::Error) -> Option<&tonic::Status> {
    error.get_ref()?.downcast_ref()
}
