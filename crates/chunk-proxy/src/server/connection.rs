use std::{future::Future, io, time::Duration};

use chunk_protocol::{
    McString, decode_packet, encode_packet,
    versions::{
        SUPPORTED,
        v26_2::{Handshake, LoginDisconnect, Ping, Pong, StatusRequest},
    },
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    time::{Instant, timeout_at},
};

use super::{
    Responses,
    authentication::{Authenticated, Authentication},
    transport::{Transport, invalid_data},
};

const INITIAL_FRAME_LIMIT: usize = 4096;

/// A connection whose handshake was read.
pub(super) struct Opened<S> {
    pub transport: Transport<S>,
    pub handshake: Handshake,
}

impl<S> Opened<S> {
    /// Whether the client asks for status rather than to log in.
    pub fn status(&self) -> bool {
        self.handshake.next_state.0 == 1
    }

    pub fn host(&self) -> &str {
        self.handshake.server_address.as_str()
    }
}

/// Answers status, or authenticates a login, with the gateway's own status and no route. The deadline bounds the
/// whole exchange.
pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    responses: &Responses,
    authentication: &Authentication,
    deadline: Duration,
    compression: Option<usize>,
) -> io::Result<Option<Authenticated<S>>> {
    let deadline = Instant::now() + deadline;
    within(deadline, async {
        let opened = open(stream).await?;
        if opened.status() {
            status(opened.transport, async { Ok(responses.status.clone()) }).await?;
            return Ok(None);
        }
        login(opened, responses, authentication, compression, deadline).await
    })
    .await
}

/// Reads the handshake, which must ask for status, a login, or a login transferred from another server.
pub(super) async fn open<S: AsyncRead + AsyncWrite + Unpin>(stream: S) -> io::Result<Opened<S>> {
    let mut transport = Transport::new(stream);
    let handshake =
        decode_packet::<Handshake>(&transport.read_frame(INITIAL_FRAME_LIMIT).await?).map_err(invalid_data)?;
    if !matches!(handshake.next_state.0, 1..=3) {
        return Err(invalid_data("unsupported handshake intention"));
    }
    Ok(Opened { transport, handshake })
}

/// Answers the status request with the packet `status` returns, then the ping, if one comes.
pub(super) async fn status<S: AsyncRead + AsyncWrite + Unpin>(
    mut transport: Transport<S>,
    status: impl Future<Output = io::Result<Vec<u8>>>,
) -> io::Result<()> {
    decode_packet::<StatusRequest>(&transport.read_frame(INITIAL_FRAME_LIMIT).await?).map_err(invalid_data)?;
    transport.write_encoded(&status.await?).await?;
    let frame = match transport.read_frame(INITIAL_FRAME_LIMIT).await {
        Ok(frame) => frame,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof && !transport.has_buffered_data() => {
            return transport.shutdown().await;
        }
        Err(error) => return Err(error),
    };
    let ping = decode_packet::<Ping>(&frame).map_err(invalid_data)?;
    transport.write_packet(&Pong { payload: ping.payload }).await?;
    transport.shutdown().await
}

/// Authenticates a login of a supported version; another version is told which ones are, and yields `None`.
pub(super) async fn login<S: AsyncRead + AsyncWrite + Unpin>(
    opened: Opened<S>,
    responses: &Responses,
    authentication: &Authentication,
    compression: Option<usize>,
    deadline: Instant,
) -> io::Result<Option<Authenticated<S>>> {
    let Opened { mut transport, handshake } = opened;
    let protocol = handshake.protocol_version.0;
    if !SUPPORTED.iter().any(|version| version.protocol == protocol) {
        transport.write_encoded(&responses.unsupported_version).await?;
        transport.shutdown().await?;
        return Ok(None);
    }
    authentication.login(transport, protocol, compression, deadline).await.map(Some)
}

/// Refuses a login with `reason`.
pub(super) async fn refuse<S: AsyncRead + AsyncWrite + Unpin>(
    transport: &mut Transport<S>,
    reason: &str,
) -> io::Result<()> {
    let reason = McString::new(serde_json::json!({ "text": reason }).to_string()).map_err(invalid_data)?;
    transport.write_encoded(&encode_packet(&LoginDisconnect { reason }).map_err(invalid_data)?).await?;
    transport.shutdown().await
}

/// Runs `exchange` until `deadline`.
pub(super) async fn within<T>(deadline: Instant, exchange: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    timeout_at(deadline, exchange)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "initial exchange timed out"))?
}

#[cfg(test)]
mod tests;
