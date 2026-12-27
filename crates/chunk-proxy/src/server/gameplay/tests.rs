use super::*;
use crate::server::transport::{WRITE_TIMEOUT, within};
use chunk_protocol::{
    BoundedArray, Uuid,
    versions::v26_4::{ConfigurationClientInformationParticleStatus, FinishConfiguration, LoginSuccessPropertiesEntry},
};

#[tokio::test]
async fn native_login_survives_a_reset_presents_capability_and_preserves_profile_and_settings() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = listener.local_addr().unwrap().to_string();
    let setup = PlayerSetup { operation_id: "operation".into(), capability: vec![7; 32] };
    let authenticated = authenticated();
    let settings = settings();
    let expected = settings.clone();
    let mut profile = authenticated.profile.clone();
    profile.session_id = Uuid([3; 16]);
    let task = tokio::spawn(async move {
        // The kernel may reset a connection an overflowing listener never accepted, and the login dials again.
        let (reset, _) = listener.accept().await.unwrap();
        reset.set_zero_linger().unwrap();
        drop(reset);
        let (socket, _) = listener.accept().await.unwrap();
        let mut backend = Transport::new(socket);
        let handshake = decode_packet::<Handshake>(&backend.read_frame(4096).await.unwrap()).unwrap();
        assert_eq!(handshake.protocol_version, VarInt(779));
        assert_eq!(handshake.next_state, VarInt(2));
        let start = decode_packet::<LoginStart>(&backend.read_frame(4096).await.unwrap()).unwrap();
        assert_eq!(start.player_uuid, profile.uuid);
        assert_eq!(start.username, profile.username);
        backend
            .write_packet(&LoginPluginRequest {
                message_id: VarInt(17),
                channel: McString::new("chunk:delivery").unwrap(),
                data: RemainingBytes::new(vec![]).unwrap(),
            })
            .await
            .unwrap();
        let response = decode_packet::<LoginPluginResponse>(&backend.read_frame(4096).await.unwrap()).unwrap();
        assert_eq!(response.message_id, VarInt(17));
        // The JVM decodes field 1 as the operation ID and field 2 as the capability.
        let mut payload = vec![0x0a, 9];
        payload.extend_from_slice(b"operation");
        payload.extend([0x12, 32]);
        payload.extend([7; 32]);
        assert_eq!(response.data.unwrap().as_slice(), payload);
        backend.write_packet(&profile).await.unwrap();
        backend.write_packet(&FinishConfiguration).await.unwrap();
        decode_packet::<LoginAcknowledged>(&backend.read_frame(4096).await.unwrap()).unwrap();
        assert_eq!(
            decode_packet::<ConfigurationClientInformation>(&backend.read_frame(4096).await.unwrap()).unwrap(),
            expected
        );
    });
    let mut internal =
        within(WRITE_TIMEOUT, login(&authenticated, &settings, &endpoint, &MachineAddresses::Private, setup))
            .await
            .unwrap();
    decode_packet::<FinishConfiguration>(&internal.read_frame(4096).await.unwrap()).unwrap();
    task.await.unwrap();
}

fn authenticated() -> Authenticated<tokio::io::Empty> {
    Authenticated {
        protocol_version: 779,
        transport: Transport::new(tokio::io::empty()),
        profile: LoginSuccess {
            session_id: Uuid([2; 16]),
            uuid: Uuid([1; 16]),
            username: McString::new("Alex").unwrap(),
            properties: BoundedArray::new(vec![LoginSuccessPropertiesEntry {
                name: McString::new("textures").unwrap(),
                value: McString::new("value").unwrap(),
                signature: Some(McString::new("signature").unwrap()),
            }])
            .unwrap(),
            options: 0,
        },
    }
}

fn settings() -> ConfigurationClientInformation {
    ConfigurationClientInformation {
        locale: McString::new("en_US").unwrap(),
        view_distance: 8,
        chat_flags: VarInt(0),
        chat_colors: true,
        skin_parts: 127,
        main_hand: VarInt(1),
        enable_text_filtering: false,
        enable_server_listing: true,
        particle_status: ConfigurationClientInformationParticleStatus::All,
    }
}

#[tokio::test]
async fn dials_only_private_endpoints_of_the_environments_machines() {
    let any = MachineAddresses::Private;
    for endpoint in ["127.0.0.1:25565", "10.1.2.3:25565", "[fdaa::1]:25565", "[::ffff:192.168.0.2]:25565"] {
        assert!(destination(endpoint, &any).is_ok(), "{endpoint}");
    }
    for endpoint in
        ["203.0.113.1:25565", "169.254.169.254:80", "[fe80::1]:25565", "[2001:db8::1]:25565", "0.0.0.0:25565"]
    {
        assert_eq!(destination(endpoint, &any).unwrap_err().kind(), io::ErrorKind::InvalidData, "{endpoint}");
    }
    let setup = PlayerSetup { operation_id: "operation".into(), capability: vec![7; 32] };
    let (authenticated, settings) = (authenticated(), settings());
    let public = login(&authenticated, &settings, "203.0.113.1:25565", &any, setup.clone());
    let Err(error) = within(WRITE_TIMEOUT, public).await else {
        panic!("a public gameplay endpoint was dialed");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);

    // Another tenant's machine is private, but not this environment's.
    let own = MachineAddresses::Only(["10.0.0.5".parse().unwrap()].into());
    assert!(destination("10.0.0.5:25565", &own).is_ok());
    let foreign = login(&authenticated, &settings, "10.0.0.6:25565", &own, setup);
    let Err(error) = within(WRITE_TIMEOUT, foreign).await else {
        panic!("another environment's machine was dialed");
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
}
