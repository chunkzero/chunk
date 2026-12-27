use std::{io, time::Duration};

use super::transport::{Transport, invalid_data};
use chunk_protocol::{
    BoundedArray, ByteArray, McString, Uuid, VarInt, decode_packet,
    versions::v26_4::{
        ApplyOptions, EncryptionRequest, EncryptionResponse, LoginAcknowledged, LoginDisconnect, LoginStart,
        LoginSuccess, LoginSuccessPropertiesEntry, OptionsApplied, SetCompression,
    },
};
use openssl::{
    hash::{MessageDigest, hash},
    pkey::PKey,
    rand::rand_bytes,
};
use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, timeout_at},
};

mod session_keys;

use session_keys::{Exchange, SessionKeys};

const SESSION_SERVER: &str = "https://sessionserver.mojang.com/session/minecraft/hasJoined";
const LOGIN_FRAME_LIMIT: usize = 4096;
const PROFILE_LIMIT: usize = 65536;
/// Connection options the login packets turn on, as bits.
const ENCRYPTION: u8 = 1;
const COMPRESSION: u8 = 2;
/// The name the gateway takes in the key exchange, as vanilla servers do.
const SERVER_NAME: &str = "server";

pub(super) struct Authentication {
    client: Client,
    endpoint: Url,
    offline: bool,
}

/// A client that failed authentication, as `PermissionDenied`: it sent no Login Start before the login deadline; or,
/// once sent the encryption request, it closed or reset the connection, as offline-mode clients close it, sent
/// anything but a valid Encryption Response, or sent nothing before the deadline; or the session service didn't vouch
/// for the name it claimed.
fn unauthenticated(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, reason.into())
}

/// An authenticated identity and its connection, after Login Acknowledged.
pub(super) struct Authenticated<S> {
    pub protocol_version: i32,
    pub profile: LoginSuccess,
    pub transport: Transport<S>,
}

impl Authentication {
    /// With `offline`, logins skip encryption and Mojang verification, as vanilla offline mode does.
    pub(super) fn new(offline: bool) -> io::Result<Self> {
        let client = Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(io::Error::other)?;
        let endpoint = Url::parse(SESSION_SERVER).map_err(io::Error::other)?;
        Ok(Self { client, endpoint, offline })
    }

    pub(super) async fn login<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        mut transport: Transport<S>,
        protocol_version: i32,
        compression: Option<usize>,
        deadline: Instant,
    ) -> io::Result<Authenticated<S>> {
        let profile = self.negotiate(&mut transport, protocol_version, compression, deadline).await?;
        Ok(Authenticated { protocol_version, profile, transport })
    }

    async fn negotiate<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        transport: &mut Transport<S>,
        protocol: i32,
        compression: Option<usize>,
        deadline: Instant,
    ) -> io::Result<LoginSuccess> {
        let start = timeout_at(deadline, transport.read_frame(LOGIN_FRAME_LIMIT))
            .await
            .map_err(|_| unauthenticated("no Login Start before the login deadline"))??;
        let start = decode_packet::<LoginStart>(&start).map_err(invalid_data)?;
        if !valid_username(start.username.as_str()) {
            return Err(invalid_data("invalid login username"));
        }
        let mut profile = if self.offline {
            offline_profile(start.username.as_str())?
        } else {
            self.authenticate(transport, protocol, start.username.as_str(), deadline).await?
        };
        if let Some(threshold) = compression {
            transport
                .write_packet(&SetCompression { threshold: VarInt(i32::try_from(threshold).map_err(invalid_data)?) })
                .await?;
            profile.options = COMPRESSION;
        }
        transport.write_packet(&profile).await?;
        decode_packet::<LoginAcknowledged>(&transport.read_frame(LOGIN_FRAME_LIMIT).await?).map_err(invalid_data)?;
        // Compression starts with the first packet each side sends after Login Success and its acknowledgment.
        if let Some(threshold) = compression {
            transport.enable_compression(threshold);
        }
        Ok(profile)
    }

    /// Verifies the session with Mojang and encrypts the connection.
    async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        transport: &mut Transport<S>,
        protocol: i32,
        username: &str,
        deadline: Instant,
    ) -> io::Result<LoginSuccess> {
        let key = PKey::generate_x25519()?;
        let public_key = key.public_key_to_der()?;
        let mut salt = [0; 8];
        rand_bytes(&mut salt)?;
        let salt = i64::from_be_bytes(salt);
        transport
            .write_packet(&EncryptionRequest {
                salt,
                server_id: McString::new(SERVER_NAME).map_err(invalid_data)?,
                public_key: ByteArray::new(public_key.clone()).map_err(invalid_data)?,
                should_authenticate: true,
            })
            .await?;
        let answer = async {
            let frame = transport.read_frame(LOGIN_FRAME_LIMIT).await?;
            let response = decode_packet::<EncryptionResponse>(&frame).map_err(invalid_data)?;
            let client_key = response.public_key.as_slice();
            let exchange = Exchange {
                protocol,
                salt,
                authenticate: true,
                server_name: SERVER_NAME,
                server_key: &public_key,
                client_name: username,
                client_key,
            };
            let keys = SessionKeys::derive(&key, client_key, &exchange)?;
            if !openssl::memcmp::eq(&keys.signature, &response.signature) {
                return Err(invalid_data("signature mismatch"));
            }
            Ok(keys)
        };
        // Every way this fails is the client's doing: closing, resetting, or sending anything but a valid response.
        let keys = timeout_at(deadline, answer)
            .await
            .map_err(|_| unauthenticated("no answer to the encryption request before the login deadline"))?
            .map_err(|error| unauthenticated(format!("no valid answer to the encryption request: {error}")))?;
        match self.verify(username, &keys.server_id).await {
            Ok(profile) => {
                transport.write_packet(&ApplyOptions { options: ENCRYPTION }).await?;
                decode_packet::<OptionsApplied>(&transport.read_frame(LOGIN_FRAME_LIMIT).await?)
                    .map_err(invalid_data)?;
                transport.enable_encryption(&keys.to_client, &keys.to_server)?;
                Ok(profile)
            }
            Err(error) => {
                let rejection = LoginDisconnect {
                    reason: McString::new(r#"{"text":"Unable to authenticate with Minecraft. Please try again."}"#)
                        .map_err(invalid_data)?,
                };
                let _ = transport.write_packet(&rejection).await;
                let _ = transport.shutdown().await;
                Err(error)
            }
        }
    }

    async fn verify(&self, username: &str, server_id: &str) -> io::Result<LoginSuccess> {
        let mut response = self
            .client
            .get(self.endpoint.clone())
            .query(&[("username", username), ("serverId", server_id)])
            .send()
            .await
            .map_err(|_| io::Error::other("session service request failed"))?;
        // The session service answers a session it can't verify with No Content; other statuses are its own failures.
        if response.status() == StatusCode::NO_CONTENT {
            return Err(unauthenticated("session was not verified"));
        }
        if response.status() != StatusCode::OK {
            return Err(invalid_data("session service failed"));
        }
        if response.content_length().is_some_and(|length| length > PROFILE_LIMIT as u64) {
            return Err(invalid_data("session profile too large"));
        }
        let mut body = Vec::new();
        while let Some(chunk) =
            response.chunk().await.map_err(|_| io::Error::other("session service response failed"))?
        {
            if chunk.len() > PROFILE_LIMIT - body.len() {
                return Err(invalid_data("session profile too large"));
            }
            body.extend_from_slice(&chunk);
        }
        parse_profile(&body, username)
    }
}

/// The profile vanilla offline mode assigns: Java's `UUID.nameUUIDFromBytes("OfflinePlayer:" + name)` and no properties.
fn offline_profile(username: &str) -> io::Result<LoginSuccess> {
    let digest = hash(MessageDigest::md5(), format!("OfflinePlayer:{username}").as_bytes())?;
    let uuid = uuid::Builder::from_md5_bytes(digest.as_ref().try_into().expect("MD5 digest length")).into_uuid();
    Ok(LoginSuccess {
        session_id: Uuid(*uuid::Uuid::new_v4().as_bytes()),
        uuid: Uuid(uuid.into_bytes()),
        username: McString::new(username).map_err(invalid_data)?,
        properties: BoundedArray::new(Vec::new()).map_err(invalid_data)?,
        options: 0,
    })
}

fn valid_username(name: &str) -> bool {
    !name.is_empty() && name.len() <= 16 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Deserialize)]
struct SessionProfile {
    id: String,
    name: String,
    properties: Vec<Property>,
}

#[derive(Deserialize)]
struct Property {
    name: String,
    value: String,
    signature: Option<String>,
}

fn parse_profile(bytes: &[u8], username: &str) -> io::Result<LoginSuccess> {
    let profile: SessionProfile = serde_json::from_slice(bytes).map_err(|_| invalid_data("invalid session profile"))?;
    if !valid_username(&profile.name)
        || !profile.name.eq_ignore_ascii_case(username)
        || profile.id.len() != 32
        || !profile.id.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(unauthenticated("session profile identity mismatch"));
    }
    let mut uuid = [0; 16];
    for (output, pair) in uuid.iter_mut().zip(profile.id.as_bytes().as_chunks::<2>().0) {
        let hex = std::str::from_utf8(pair).map_err(|_| invalid_data("invalid profile UUID"))?;
        *output = u8::from_str_radix(hex, 16).map_err(|_| invalid_data("invalid profile UUID"))?;
    }
    let properties = profile
        .properties
        .into_iter()
        .map(|property| {
            Ok(LoginSuccessPropertiesEntry {
                name: McString::new(property.name)?,
                value: McString::new(property.value)?,
                signature: property.signature.map(McString::new).transpose()?,
            })
        })
        .collect::<chunk_protocol::Result<Vec<_>>>()
        .map_err(invalid_data)?;
    Ok(LoginSuccess {
        session_id: Uuid(*uuid::Uuid::new_v4().as_bytes()),
        uuid: Uuid(uuid),
        username: McString::new(profile.name).map_err(invalid_data)?,
        properties: BoundedArray::new(properties).map_err(invalid_data)?,
        options: 0,
    })
}

#[cfg(test)]
mod tests;
