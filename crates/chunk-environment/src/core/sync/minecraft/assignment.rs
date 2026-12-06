//! What a Minecraft gateway needs to join a claim's player: the protocol version the destination JVM speaks and the
//! resource packs its app declares, which core puts in `ClaimAssignment.adapter`.

use super::super::{SyncService, errors};
use chunk_proto::{
    minecraft::v1::{Assignment, ResourcePack},
    sync::v1::Error,
};
use prost::Message;

/// The encoded [`Assignment`] for a claim of a session of `session_type` that runs `deployment` on a JVM speaking
/// `protocol`.
pub(in super::super) fn encode(
    service: &SyncService,
    protocol: i32,
    deployment: &str,
    session_type: &str,
) -> Result<Vec<u8>, Error> {
    let packs = packs(service, deployment, session_type)?;
    Ok(Assignment { protocol, packs }.encode_to_vec())
}

/// The resource packs the app of `session_type` declares, as `deployment` pins them.
fn packs(service: &SyncService, deployment: &str, session_type: &str) -> Result<Vec<ResourcePack>, Error> {
    let app = session_type.split_once('/').map_or(session_type, |(app, _)| app);
    let release = service.control.release(deployment).map_err(|failure| errors::operation(&failure))?;
    let packs = release.map(|release| release.assets.packs(app)).unwrap_or_default();
    let packs = packs.into_iter().map(|pack| ResourcePack {
        id: pack.id.to_vec(),
        url: pack.url,
        sha1: pack.sha1,
        required: pack.required,
        prompt: pack.prompt.unwrap_or_default(),
    });
    Ok(packs.collect())
}
