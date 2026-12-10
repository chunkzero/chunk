//! A managed connection's claim lifecycle without a Minecraft client, for tests against a real core.

use std::{io, sync::Arc};

use chunk_proto::sync::v1::{PlayerIdentity, SessionDemand};

use super::{Assignment, Claim, ClaimGuard, Claimed, activate, arrive, claim};
use crate::{
    GatewayCredential, MachineAddresses,
    server::platform::{Platform, PlatformTarget},
};

/// A proxy's tenants, through which claims are made as its connections make them.
#[derive(Clone)]
pub struct Tenants(pub(in crate::server) Arc<crate::server::tenants::Tenants>);

/// Claims a login of player `uuid` into `demand` through `core` as `gateway`, as a managed connection does, activates
/// it, waits until the gateway's topic shows it arrived, then withdraws it. Returns the session the player joined.
/// # Errors
/// Reports a refused or failed claim, and an arrival the claim view never shows.
pub async fn login(
    core: &str,
    gateway: GatewayCredential,
    uuid: &str,
    username: &str,
    demand: SessionDemand,
) -> io::Result<String> {
    let target = PlatformTarget {
        core: core.into(),
        gateway,
        deployment: String::new(),
        machines: crate::routes::Machines::fixed(MachineAddresses::Private),
    };
    let platform = Platform::new(target)?;
    let (guard, assignment) = arrived(&platform, uuid, username, demand).await?;
    drop(guard);
    platform.cleanup.close();
    platform.cleanup.wait().await;
    Ok(assignment.session)
}

/// Claims a login through the tenant `host` routes to, as [`login`] does, but leaves its claim open, as a player still
/// connected through the proxy would. Returns the claim's operation ID.
/// # Errors
/// Reports a host without a route, a refused or failed claim, and an arrival the claim view never shows.
pub async fn hold(
    tenants: &Tenants,
    host: &str,
    uuid: &str,
    username: &str,
    demand: SessionDemand,
) -> io::Result<String> {
    let route = tenants.0.resolve(host).ok_or_else(|| io::Error::other("no route"))?;
    let entered = tenants.0.enter(&route).map_err(|refusal| io::Error::other(refusal.reason()))?;
    let current = entered.tenant.linked(&tenants.0)?.ok_or_else(|| io::Error::other("the environment sleeps"))?;
    let (mut guard, _) = arrived(&current.platform(), uuid, username, demand).await?;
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
