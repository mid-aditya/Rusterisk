use std::net::Ipv4Addr;
use std::time::Duration;

use pbx_media::codec::{mulaw_decode, mulaw_encode, Codec, PayloadCodec};
use pbx_media::conference::{BridgeConfig, ConferenceBridge};
use tokio::net::UdpSocket;
use tokio::time::timeout;

fn rtp_packet(payload_type: u8, sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, payload_type];
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    packet.extend_from_slice(payload);
    packet
}

async fn collect_last(socket: &UdpSocket, count: usize) -> Option<Vec<u8>> {
    let mut last = None;
    let mut buffer = [0u8; 512];
    for _ in 0..count {
        let received = timeout(Duration::from_millis(500), socket.recv_from(&mut buffer)).await;
        match received {
            Ok(Ok((len, _))) => last = Some(buffer[..len].to_vec()),
            _ => break,
        }
    }
    last
}

#[tokio::test]
async fn three_participants_hear_the_other_two() {
    let bridge = ConferenceBridge::bind(
        Ipv4Addr::LOCALHOST.into(),
        PayloadCodec::new(Codec::Pcmu, 0),
        BridgeConfig::default(),
    )
    .await
    .expect("conference bridge");
    let room = bridge.addr();
    let mut sockets = Vec::new();
    for _ in 0..3 {
        sockets.push(
            UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
                .await
                .expect("participant socket"),
        );
    }

    let levels = [4_000i16, 8_000, 12_000];
    for round in 0..6u16 {
        for (index, socket) in sockets.iter().enumerate() {
            let sample = mulaw_encode(levels[index]);
            let packet = rtp_packet(0, round + 1, 160 * round as u32, &[sample; 160]);
            socket.send_to(&packet, room).await.expect("send media");
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!(bridge.participant_count(), 3);

    for (index, socket) in sockets.iter().enumerate() {
        let packet = collect_last(socket, 3).await.expect("mixed media");
        assert_eq!(packet[1] & 0x7F, 0, "room codec payload type");
        let sample = mulaw_decode(packet[12]) as i32;
        let expected: i32 = levels
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, level)| *level as i32)
            .sum();
        assert!(
            (sample - expected).abs() <= expected / 5 + 200,
            "participant {index} heard {sample}, expected about {expected}"
        );
    }
}
