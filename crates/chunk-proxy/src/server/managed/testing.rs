//! A managed connection's claim lifecycle without a Minecraft client, for tests against a real core.

use std::io;

use chunk_proto::sync::v1::{PlayerIdentity, SessionDemand};

use super::{Assignment, Claim, ClaimGuard, Claimed, activate, arrive, claim};
use crate::{PlatformTarget, Retarget, server::platform::Platform};

/// Claims a login of player `uuid` into `demand` through `target` as a managed connection does, activates it, waits
/// until the gateway's topic shows it arrived, then withdraws it. Returns the session the player joined.
/// # Errors
/// Reports a refused or failed claim, and an arrival the claim view never shows.
pub async fn login(target: PlatformTarget, uuid: &str, username: &str, demand: SessionDemand) -> io::Result<String> {
    let platform = Platform::new(target)?;
    let (guard, assignment) = arrived(&platform, uuid, username, demand).await?;
    drop(guard);
    platform.cleanup.close();
    platform.cleanup.wait().await;
    Ok(assignment.session)
}

/// Claims a login through `proxy`'s platform as [`login`] does, but leaves its claim open, as a player still connected
/// through the proxy would. Returns the claim's operation ID.
/// # Errors
/// Reports a refused or failed claim, and an arrival the claim view never shows.
pub async fn hold(proxy: &Retarget, uuid: &str, username: &str, demand: SessionDemand) -> io::Result<String> {
    let (mut guard, _) = arrived(&proxy.platform(), uuid, username, demand).await?;
    guard.armed = false;
    Ok(guard.claim.operation_id.clone())
}

async fn arrived(
    platform: &Platform,
    uuid: &str,
    username: &str,
    demand: SessionDemand,
) -> io::Result<(ClaimGuard, Assignment)> {
    let login = Claim {
        operation_id: uuid::Uuid::new_v4().to_string(),
        connection_id: platform.connection_id(),
        player: PlayerIdentity { player_id: uuid.into(), display_name: username.into(), ..Default::default() },
        demand,
        ..Claim::default()
    };
    let guard = ClaimGuard { platform: platform.clone(), claim: login, armed: true, failure: None };
    let Claimed::Placed(assignment) = claim(&guard).await? else {
        return Err(io::Error::other("core asked to route the login again"));
    };
    if !activate(&guard).await? {
        return Err(io::Error::other("the claim's session retired before activation"));
    }
    arrive(&guard, assignment.identity.clone()).await?;
    Ok((guard, *assignment))
}
