//! The Minecraft adapter's side of core: what a Minecraft gateway asks of an environment beyond claims. Its methods are
//! named `minecraft:<name>` and its topic `minecraft/command/<op>`. Nothing outside this module reads the adapter's
//! messages, which core otherwise only carries.

mod assignment;
mod commands;
mod runs;
mod topic;

pub(super) use assignment::encode as encode_assignment;
#[cfg(test)]
pub(super) use runs::RECORD;
pub(super) use runs::Runs;
pub(super) use topic::{Command, PREFIX as COMMAND_TOPIC, open as open_command};

use super::{
    SyncService,
    auth::{Class, Principal},
    errors,
};
use chunk_proto::sync::v1::{CallRequest, Error, Position};
use prost::Message;

/// Runs method `minecraft:<name>` for `principal`, which must be a gateway naming its current stream, returning its
/// encoded result.
pub(super) async fn call(
    service: &SyncService,
    principal: &Principal,
    name: &str,
    request: CallRequest,
) -> Result<(Option<Position>, Vec<u8>), Error> {
    let method = commands::Method::parse(name).ok_or_else(|| errors::invalid("unknown method"))?;
    let Class::Gateway { id } = &principal.class else {
        return Err(errors::denied("only a gateway runs commands"));
    };
    if !request.deployment.is_empty() {
        return Err(errors::invalid("a command method takes no deployment"));
    }
    service.fences.check(&request.stream, &principal.credential)?;
    Ok((None, commands::call(service, id, &principal.credential, method, request).await?))
}

fn decode<T: Message + Default>(arguments: &[u8]) -> Result<T, Error> {
    T::decode(arguments).map_err(|_| errors::invalid("arguments are not the method's message"))
}
