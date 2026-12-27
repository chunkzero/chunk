use super::*;
use chunk_protocol::{
    decode_packet,
    versions::v26_4::{ConfigurationKeepAliveResponse, LoginAcknowledged},
};

#[test]
fn compressed_frames_enforce_threshold_and_exact_size() {
    let body = [1; 4096];
    let mut framed = Vec::new();
    encode_frame(&mut framed, &body, Some(256)).unwrap();
    let mut buffer = BytesMut::from(framed.as_slice());
    let frame = decode_frame(&mut buffer, MAX_FRAME_SIZE).unwrap().unwrap();
    assert_eq!(&inflate(&frame, 256, 4096).unwrap()[..], &body);
    assert!(inflate(&frame, 256, 4095).is_err());
    assert!(inflate(&frame.slice(..frame.len() - 1), 256, 4096).is_err());
    assert!(inflate(&Bytes::from_static(&[0, 1, 2]), 2, 4096).is_err());
    assert!(inflate(&Bytes::from_static(&[0]), 256, 4096).is_err());
    assert!(inflate(&Bytes::from_static(&[0xff, 0xff, 0xff, 0xff, 0x0f]), 256, 4096).is_err());
    let mut smaller = frame.to_vec();
    smaller[0] = 0xff;
    smaller[1] = 0x1f;
    assert!(inflate(&smaller.into(), 256, 4096).is_err());
}

#[tokio::test]
async fn encryption_switch_decrypts_buffered_bytes_and_keeps_cipher_state_between_reads() {
    let (mut client, server) = tokio::io::duplex(4096);
    let key = StreamKey { key: Zeroizing::new([0x12; 16]), iv: [0x12; 16] };
    let mut cipher = cfb8(&key, true).unwrap();
    let acknowledgment = encode_packet(&LoginAcknowledged).unwrap();
    let mut encrypted = acknowledgment.clone();
    apply(&mut cipher, &mut encrypted).unwrap();
    let mut wire = acknowledgment;
    wire.extend(encrypted);
    client.write_all(&wire).await.unwrap();
    let mut server = Transport::new(server);
    server.read_frame(4096).await.unwrap();
    assert!(server.has_buffered_data());
    server.enable_encryption(&key, &key).unwrap();
    decode_packet::<LoginAcknowledged>(&server.read_frame(4096).await.unwrap()).unwrap();
    let mut encrypted = encode_packet(&ConfigurationKeepAliveResponse { keep_alive_id: 42 }).unwrap();
    apply(&mut cipher, &mut encrypted).unwrap();
    let sender = async {
        for byte in encrypted {
            client.write_all(&[byte]).await.unwrap();
            tokio::task::yield_now().await;
        }
    };
    let receiver = async {
        assert_eq!(
            decode_packet::<ConfigurationKeepAliveResponse>(&server.read_frame(4096).await.unwrap())
                .unwrap()
                .keep_alive_id,
            42
        );
    };
    tokio::join!(sender, receiver);
}

/// A distinct, poorly compressible packet body.
fn numbered(index: u32) -> Vec<u8> {
    let mut state = index;
    let mut body = vec![0x7f];
    for _ in 0..4096 {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        body.extend(state.to_le_bytes());
    }
    body
}

#[tokio::test]
async fn sent_output_is_released_and_stays_decodable_while_a_peer_keeps_reading_and_writing() {
    const PACKETS: u32 = 256;
    let (peer, server) = tokio::io::duplex(4096);
    let (mut peer, mut server) = (Transport::new(peer), Transport::new(server));
    let key = StreamKey { key: Zeroizing::new([7; 16]), iv: [7; 16] };
    for transport in [&mut peer, &mut server] {
        transport.enable_encryption(&key, &key).unwrap();
        transport.enable_compression(256);
    }
    let peer = tokio::spawn(async move {
        for index in 0..PACKETS {
            peer.write_body(&[0x01]).await.unwrap();
            assert_eq!(peer.read_frame(32 * 1024).await.unwrap(), numbered(index));
        }
    });
    let mut queued = 0;
    while queued < PACKETS {
        if server.queued() < RETAINED_CAPACITY {
            server.queue(&numbered(queued)).unwrap();
            queued += 1;
        }
        server.pump(Some(64)).await.unwrap();
        assert!(server.output.len() <= 3 * RETAINED_CAPACITY, "output grew to {} bytes", server.output.len());
    }
    server.flush().await.unwrap();
    peer.await.unwrap();
}
