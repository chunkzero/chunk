use super::super::connection;
use super::*;
use chunk_protocol::versions::v26_4::{ConfigurationKeepAliveResponse, Handshake};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    task::JoinHandle,
    time::timeout,
};

async fn mock_session(response: String) -> (Authentication, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut auth = Authentication::new(false).unwrap();
    auth.endpoint = Url::parse(&format!("http://{}/hasJoined", listener.local_addr().unwrap())).unwrap();
    auth.client = Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let request = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
            assert!(request.len() < 8192);
        }
        stream.write_all(response.as_bytes()).await.unwrap();
        String::from_utf8(request).unwrap()
    });
    (auth, request)
}

/// A login deadline no test reaches.
fn far() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn http_response(status: &str, body: &str) -> String {
    format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
}

fn profile_json() -> String {
    serde_json::json!({
        "id": "00112233445566778899aabbccddeeff", "name": "Alex",
        "properties": [{"name": "textures", "value": "x".repeat(1024), "signature": "signed"}]
    })
    .to_string()
}

/// Alex's answer to `request`, and the keys it derives.
fn answer(request: &EncryptionRequest) -> (EncryptionResponse, SessionKeys) {
    let key = PKey::generate_x25519().unwrap();
    let client_key = key.public_key_to_der().unwrap();
    let exchange = Exchange {
        protocol: 779,
        salt: request.salt,
        authenticate: request.should_authenticate,
        server_name: request.server_id.as_str(),
        server_key: request.public_key.as_slice(),
        client_name: "Alex",
        client_key: &client_key,
    };
    let keys = SessionKeys::derive(&key, request.public_key.as_slice(), &exchange).unwrap();
    (EncryptionResponse { public_key: ByteArray::new(client_key).unwrap(), signature: keys.signature }, keys)
}

/// Answers `request` and encrypts the connection once the gateway asks for it, returning the ID joined with Mojang.
async fn encrypt<S: AsyncRead + AsyncWrite + Unpin>(client: &mut Transport<S>, request: &EncryptionRequest) -> String {
    let (response, keys) = answer(request);
    client.write_packet(&response).await.unwrap();
    let options = decode_packet::<ApplyOptions>(&client.read_frame(4096).await.unwrap()).unwrap();
    assert_eq!(options.options, ENCRYPTION);
    client.write_packet(&OptionsApplied).await.unwrap();
    client.enable_encryption(&keys.to_server, &keys.to_client).unwrap();
    keys.server_id
}

fn login_handshake() -> Handshake {
    Handshake {
        protocol_version: VarInt(779),
        server_address: McString::new("localhost").unwrap(),
        server_port: 25565,
        next_state: VarInt(2),
    }
}

/// Reads a connection's handshake and authenticates its login within ten seconds, as the listener does.
async fn open_and_login<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    auth: &Authentication,
) -> io::Result<Option<Authenticated<S>>> {
    let deadline = Instant::now() + Duration::from_secs(10);
    connection::within(deadline, async {
        connection::login(connection::open(stream).await?, &[], auth, None, deadline).await
    })
    .await
}

async fn begin_login<S: AsyncRead + AsyncWrite + Unpin>(client: &mut Transport<S>) -> EncryptionRequest {
    client
        .write_packet(&LoginStart { username: McString::new("Alex").unwrap(), player_uuid: Uuid([0xff; 16]) })
        .await
        .unwrap();
    decode_packet::<EncryptionRequest>(&client.read_frame(4096).await.unwrap()).unwrap()
}

#[tokio::test]
async fn authenticated_profile_reaches_configuration_with_each_compression_mode() {
    timeout(Duration::from_secs(10), async {
        for compression in [None, Some(0), Some(256)] {
            let (auth, request_task) = mock_session(http_response("200 OK", &profile_json())).await;
            let (client, server) = tokio::io::duplex(8192);
            let mut client = Transport::new(client);
            let server = async {
                let mut accepted = auth.login(Transport::new(server), 779, compression, far()).await.unwrap();
                assert_eq!(
                    accepted.profile.uuid,
                    Uuid([0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff])
                );
                assert_eq!(accepted.profile.properties.as_slice()[0].signature.as_ref().unwrap().as_str(), "signed");
                // A coalesced configuration packet survives the transition together with the identity.
                let frame = accepted.transport.read_frame(4096).await.unwrap();
                assert_eq!(decode_packet::<ConfigurationKeepAliveResponse>(&frame).unwrap().keep_alive_id, 42);
            };
            let client = async {
                let request = begin_login(&mut client).await;
                assert!(request.should_authenticate);
                let server_id = encrypt(&mut client, &request).await;
                if let Some(threshold) = compression {
                    let packet = decode_packet::<SetCompression>(&client.read_frame(4096).await.unwrap()).unwrap();
                    assert_eq!(packet.threshold.0, i32::try_from(threshold).unwrap());
                }
                let profile = decode_packet::<LoginSuccess>(&client.read_frame(65536).await.unwrap()).unwrap();
                assert_eq!(profile.username.as_str(), "Alex");
                assert_eq!(profile.properties.as_slice()[0].value.as_str(), "x".repeat(1024));
                assert_eq!(profile.options, if compression.is_some() { COMPRESSION } else { 0 });
                client.write_packet(&LoginAcknowledged).await.unwrap();
                if let Some(threshold) = compression {
                    client.enable_compression(threshold);
                }
                client.write_packet(&ConfigurationKeepAliveResponse { keep_alive_id: 42 }).await.unwrap();
                server_id
            };
            let ((), server_id) = tokio::join!(server, client);
            let request = request_task.await.unwrap();
            let query = Url::parse(&format!("http://localhost{}", request.split_whitespace().nth(1).unwrap())).unwrap();
            let params: std::collections::HashMap<_, _> = query.query_pairs().collect();
            assert_eq!(params["username"], "Alex");
            assert_eq!(params["serverId"], server_id);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn offline_login_skips_encryption_and_uses_the_vanilla_offline_uuid() {
    timeout(Duration::from_secs(5), async {
        let auth = Authentication::new(true).unwrap();
        let (client, server) = tokio::io::duplex(8192);
        let mut client = Transport::new(client);
        let server = async {
            let accepted = auth.login(Transport::new(server), 779, Some(256), far()).await.unwrap();
            assert_eq!(accepted.profile.uuid.0, *uuid::uuid!("b50ad385-829d-3141-a216-7e7d7539ba7f").as_bytes());
        };
        let client = async {
            client
                .write_packet(&LoginStart { username: McString::new("Notch").unwrap(), player_uuid: Uuid([0xff; 16]) })
                .await
                .unwrap();
            // The first reply is unencrypted Set Compression rather than an Encryption Request.
            decode_packet::<SetCompression>(&client.read_frame(4096).await.unwrap()).unwrap();
            let profile = decode_packet::<LoginSuccess>(&client.read_frame(4096).await.unwrap()).unwrap();
            assert_eq!(profile.username.as_str(), "Notch");
            assert!(profile.properties.as_slice().is_empty());
            client.write_packet(&LoginAcknowledged).await.unwrap();
        };
        tokio::join!(server, client);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn rejected_session_receives_a_disconnect() {
    timeout(Duration::from_secs(5), async {
        let (auth, request_task) = mock_session(http_response("204 No Content", "")).await;
        let (client, server) = tokio::io::duplex(8192);
        let mut client = Transport::new(client);
        let server = async {
            let error = auth.login(Transport::new(server), 779, Some(256), far()).await.err().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        };
        let client = async {
            let request = begin_login(&mut client).await;
            client.write_packet(&answer(&request).0).await.unwrap();
            let frame = client.read_frame(4096).await.unwrap();
            let rejection = decode_packet::<LoginDisconnect>(&frame).unwrap();
            assert!(rejection.reason.as_str().contains("Unable to authenticate"));
            assert_eq!(client.read_frame(4096).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
        };
        tokio::join!(server, client);
        request_task.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn session_service_fails_closed_on_bad_status_and_oversized_bodies() {
    for response in [
        http_response("503 Service Unavailable", ""),
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nContent-Length: 0\r\n\r\n".into(),
        "HTTP/1.1 200 OK\r\nContent-Length: 65537\r\n\r\n".into(),
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10001\r\n{}\r\n0\r\n\r\n", " ".repeat(65537)),
        http_response("200 OK", "{}"),
    ] {
        let (auth, request) = mock_session(response).await;
        let error = auth.verify("Alex", "hash").await.unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::PermissionDenied, "the session service's own failure: {error}");
        request.await.unwrap();
    }
}

#[tokio::test]
async fn a_client_that_answers_the_encryption_request_with_anything_but_a_valid_response_failed() {
    let auth = Authentication::new(false).unwrap();
    // None closes instead of answering.
    for (answer, why) in [
        (None, "closed"),
        (Some(&[0x01][..]), "a truncated Encryption Response"),
        (Some(&[0x00, 0x04, b'A', b'l', b'e', b'x']), "another packet"),
        (Some(&[0x01; 5000]), "a frame beyond the limit"),
    ] {
        let (client, server) = tokio::io::duplex(8192);
        let mut client = Transport::new(client);
        let server = auth.login(Transport::new(server), 779, None, far());
        let client = async move {
            begin_login(&mut client).await;
            if let Some(answer) = answer {
                client.write_body(answer).await.unwrap();
            }
        };
        let (error, ()) = tokio::join!(server, client);
        let error = error.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{why}: {error}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_client_silent_until_the_login_deadline_failed() {
    let auth = Authentication::new(false).unwrap();
    // Silent after the handshake, then after the encryption request.
    for sends_login_start in [false, true] {
        let (client, server) = tokio::io::duplex(8192);
        let mut client = Transport::new(client);
        let server = open_and_login(server, &auth);
        let client = async {
            client.write_packet(&login_handshake()).await.unwrap();
            if sends_login_start {
                begin_login(&mut client).await;
            }
            client
        };
        let (error, _client) = tokio::join!(server, client);
        let error = error.err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "login start sent: {sends_login_start}: {error}");
    }
}

#[tokio::test]
async fn a_client_whose_signature_does_not_match_the_exchange_failed() {
    let auth = Authentication::new(false).unwrap();
    let (client, server) = tokio::io::duplex(8192);
    let mut client = Transport::new(client);
    let server = auth.login(Transport::new(server), 779, None, far());
    let client = async {
        let request = begin_login(&mut client).await;
        let (response, _) = answer(&EncryptionRequest { salt: request.salt ^ 1, ..request });
        client.write_packet(&response).await.unwrap();
        client
    };
    let (error, _client) = tokio::join!(server, client);
    let error = error.err().unwrap();
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
}

#[test]
fn session_identity_is_validated_and_properties_preserved() {
    let valid = profile_json();
    assert!(parse_profile(valid.as_bytes(), "alex").is_ok());
    assert!(parse_profile(valid.as_bytes(), "SomeoneElse").is_err());
    assert!(
        parse_profile(
            valid.replace("00112233445566778899aabbccddeeff", "+1112233445566778899aabbccddeeff").as_bytes(),
            "Alex"
        )
        .is_err()
    );
    for name in ["", "space name", "a/b", "é", "abcdefghijklmnopq"] {
        assert!(!valid_username(name));
    }
}

#[tokio::test]
async fn total_login_deadline_includes_acknowledgment_and_closes_the_socket() {
    let (auth, request_task) = mock_session(http_response("200 OK", &profile_json())).await;
    let (client, server) = tokio::io::duplex(8192);
    let mut client = Transport::new(client);
    let server = async {
        let result = open_and_login(server, &auth).await;
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
    };
    let client = async {
        client.write_packet(&login_handshake()).await.unwrap();
        let request = begin_login(&mut client).await;
        encrypt(&mut client, &request).await;
        decode_packet::<LoginSuccess>(&client.read_frame(65536).await.unwrap()).unwrap();
        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(11)).await;
        assert_eq!(client.read_frame(4096).await.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    };
    tokio::join!(server, client);
    request_task.await.unwrap();
}

#[tokio::test]
async fn listener_holds_authenticated_connections_while_their_environment_wakes_and_closes_them_on_shutdown() {
    use crate::{
        Config, GatewayCredential, MachineAddresses, Pending, Proxy, Route, RouteSource, RouteTable, WakeReason,
    };
    use chunk_protocol::versions::v26_4::ConfigurationKeepAlive;
    use std::sync::Arc;
    use tokio::{
        net::TcpStream,
        sync::{oneshot, watch},
    };

    /// Routes every hostname to a sleeping environment that never finishes waking.
    struct Sleeping(watch::Sender<RouteTable>);
    impl RouteSource for Sleeping {
        fn routes(&self) -> watch::Receiver<RouteTable> {
            self.0.subscribe()
        }

        fn wake(&self, _: &str, _: WakeReason) -> Pending<'_> {
            Box::pin(std::future::pending())
        }
    }

    timeout(Duration::from_secs(5), async {
        let (auth, request_task) = mock_session(http_response("200 OK", &profile_json())).await;
        let route = Route {
            environment: "sleeping".into(),
            core: None,
            gateway: GatewayCredential { id: "gateway".into(), credential: String::new() },
            machines: MachineAddresses::Private,
            limits: None,
            sleeping: crate::Sleeping { asleep: true, ..Default::default() },
        };
        let mut proxy = Proxy::bind(
            "127.0.0.1:0".parse().unwrap(),
            Config {
                routes: Arc::new(Sleeping(watch::Sender::new(RouteTable::any(route)))),
                max_connections: std::num::NonZeroUsize::MIN,
                ..Config::default()
            },
        )
        .await
        .unwrap();
        Arc::get_mut(&mut proxy.shared).unwrap().authentication = auth;
        let address = proxy.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel();
        let server = tokio::spawn(proxy.run(async { stopped.await.map_err(io::Error::other) }));
        let mut client = Transport::new(TcpStream::connect(address).await.unwrap());
        client.write_packet(&login_handshake()).await.unwrap();
        let request = begin_login(&mut client).await;
        encrypt(&mut client, &request).await;
        decode_packet::<SetCompression>(&client.read_frame(4096).await.unwrap()).unwrap();
        decode_packet::<LoginSuccess>(&client.read_frame(65536).await.unwrap()).unwrap();
        client.write_packet(&LoginAcknowledged).await.unwrap();
        client.enable_compression(256);
        let keepalive = decode_packet::<ConfigurationKeepAlive>(&client.read_frame(4096).await.unwrap()).unwrap();
        client.write_packet(&ConfigurationKeepAliveResponse { keep_alive_id: keepalive.keep_alive_id }).await.unwrap();
        // A waiting player retains its capacity slot.
        let mut excess = TcpStream::connect(address).await.unwrap();
        let result = excess.read(&mut [0]).await;
        assert!(matches!(result, Ok(0)) || result.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset));
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
        let error = client.read_frame(4096).await.unwrap_err();
        assert!(matches!(error.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset));
        request_task.await.unwrap();
    })
    .await
    .unwrap();
}
