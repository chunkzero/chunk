use std::{io, net::SocketAddr, time::Duration};

use chunk_proto::{
    minecraft::{
        PROFILE_CLAIM,
        v1::{PlayerProperty, Profile},
    },
    sync::v1::{PlayerIdentity, PlayerSetup},
};
use chunk_protocol::{
    McString, RemainingBytes, VarInt, decode_packet,
    versions::v26_2::{
        ConfigurationClientInformation, Handshake, LoginAcknowledged, LoginPluginRequest, LoginPluginResponse,
        LoginStart, LoginSuccess,
    },
};
use prost::Message;
use tokio::net::TcpStream;

use crate::MachineAddresses;

use super::{
    authentication::Authenticated,
    configuration,
    transport::{Transport, invalid_data},
};

/// How often a login dials again after a reset. A JVM's listener queues 50 connections, and the kernel may reset more
/// when everyone who waited for the JVM to start dials it at once.
const MAX_RESETS: u32 = 10;
const RESET_DELAY: Duration = Duration::from_millis(100);

pub(super) fn identity(profile: &LoginSuccess) -> PlayerIdentity {
    let properties = profile
        .properties
        .as_slice()
        .iter()
        .map(|p| PlayerProperty {
            name: p.name.as_str().into(),
            value: p.value.as_str().into(),
            signature: p.signature.as_ref().map(|s| s.as_str().into()),
        })
        .collect();
    PlayerIdentity {
        player_id: uuid::Uuid::from_bytes(profile.uuid.0).to_string(),
        display_name: profile.username.as_str().into(),
        claims: [(PROFILE_CLAIM.to_owned(), Profile { properties }.encode_to_vec())].into(),
    }
}

pub(super) async fn login<S>(
    authenticated: &Authenticated<S>,
    settings: &ConfigurationClientInformation,
    endpoint: &str,
    machines: &MachineAddresses,
    setup: PlayerSetup,
) -> io::Result<Transport<TcpStream>> {
    if setup.capability.len() != 32 {
        return Err(invalid_data("invalid player preparation"));
    }
    let address = destination(endpoint, machines)?;
    let mut resets = 0;
    let (mut internal, challenge) = loop {
        match dial(authenticated, address).await {
            // Nothing of the player's setup was sent yet, so another connection can carry it.
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset && resets < MAX_RESETS => {
                resets += 1;
                tokio::time::sleep(RESET_DELAY).await;
            }
            dialed => break dialed?,
        }
    };
    if challenge.channel.as_str() != "chunk:delivery" {
        return Err(invalid_data("unexpected login plugin request"));
    }
    internal
        .write_packet(&LoginPluginResponse {
            message_id: challenge.message_id,
            data: Some(RemainingBytes::new(setup.encode_to_vec()).map_err(invalid_data)?),
        })
        .await?;
    let profile =
        decode_packet::<LoginSuccess>(&internal.read_frame(configuration::FRAME_LIMIT).await?).map_err(invalid_data)?;
    if profile.uuid != authenticated.profile.uuid
        || profile.username != authenticated.profile.username
        || profile.properties != authenticated.profile.properties
    {
        return Err(invalid_data("destination login identity mismatch"));
    }
    internal.write_packet(&LoginAcknowledged).await?;
    internal.write_packet(settings).await?;
    Ok(internal)
}

/// Connects to the JVM at `address` and names the player, returning its request for their setup.
async fn dial<S>(
    authenticated: &Authenticated<S>,
    address: SocketAddr,
) -> io::Result<(Transport<TcpStream>, LoginPluginRequest)> {
    let socket = TcpStream::connect(address).await?;
    socket.set_nodelay(true)?;
    let mut internal = Transport::new(socket);
    internal
        .write_packet(&Handshake {
            protocol_version: VarInt(authenticated.protocol_version),
            server_address: McString::new("localhost").map_err(invalid_data)?,
            server_port: address.port(),
            next_state: VarInt(2),
        })
        .await?;
    internal
        .write_packet(&LoginStart {
            username: authenticated.profile.username.clone(),
            player_uuid: authenticated.profile.uuid,
        })
        .await?;
    let challenge = decode_packet::<LoginPluginRequest>(&internal.read_frame(4096).await?).map_err(invalid_data)?;
    Ok((internal, challenge))
}

/// The JVM's player listener, which must be one of the environment's `machines`.
fn destination(endpoint: &str, machines: &MachineAddresses) -> io::Result<SocketAddr> {
    let address: SocketAddr = endpoint.parse().map_err(invalid_data)?;
    if !machines.allows(address.ip()) {
        return Err(invalid_data("gameplay endpoint is not one of the environment's machines"));
    }
    Ok(address)
}

#[cfg(test)]
mod tests;
