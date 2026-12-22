use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use pbx_media::codec::{
    mulaw_encode, Codec, OpusState, PayloadCodec, DEFAULT_OPUS_PAYLOAD_TYPE, OPUS_FRAME_SAMPLES,
};
use pbx_media::jitter::JitterConfig;
use pbx_media::RtpRelay;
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

fn tone(samples: usize, rate: u32, frequency: f64, amplitude: f64) -> Vec<i16> {
    (0..samples)
        .map(|index| {
            let phase = 2.0 * std::f64::consts::PI * frequency * index as f64 / rate as f64;
            (phase.sin() * amplitude) as i16
        })
        .collect()
}

async fn collect(socket: &UdpSocket, expected: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut buffer = [0u8; 2048];
    while packets.len() < expected {
        let received = timeout(Duration::from_secs(1), socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        packets.push(buffer[..len].to_vec());
    }
    packets
}

fn sequence_of(packet: &[u8]) -> u16 {
    u16::from_be_bytes([packet[2], packet[3]])
}

#[tokio::test]
async fn playout_reorders_out_of_order_packets() {
    let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller socket");
    let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee socket");
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let relay = RtpRelay::bind(ip).await.expect("relay");
    relay.set_peer(true, caller.local_addr().expect("caller addr"));
    relay.set_peer(false, callee.local_addr().expect("callee addr"));
    assert!(relay.set_jitter(JitterConfig {
        min_depth: 1,
        max_latency: Duration::from_millis(200),
        ..JitterConfig::default()
    }));

    let destination = relay.caller_addr(ip).expect("caller relay addr");
    for sequence in [1u16, 3, 2] {
        let packet = rtp_packet(0, sequence, 160 * sequence as u32, b"payload");
        caller
            .send_to(&packet, destination)
            .await
            .expect("send RTP");
    }
    let packets = collect(&callee, 3).await;
    let sequences: Vec<u16> = packets.iter().map(|packet| sequence_of(packet)).collect();
    assert_eq!(sequences, vec![1, 2, 3], "playout must restore order");
    assert!(packets.iter().all(|packet| &packet[12..] == b"payload"));
}

#[tokio::test]
async fn playout_conceals_lost_packet_when_transcoding() {
    let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller socket");
    let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee socket");
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let relay = RtpRelay::bind(ip).await.expect("relay");
    relay.set_peer(true, caller.local_addr().expect("caller addr"));
    relay.set_peer(false, callee.local_addr().expect("callee addr"));
    relay
        .set_codecs(
            Some(PayloadCodec::new(Codec::Pcmu, 0)),
            Some(PayloadCodec::new(Codec::Opus, DEFAULT_OPUS_PAYLOAD_TYPE)),
        )
        .expect("codecs");
    assert!(relay.set_jitter(JitterConfig {
        min_depth: 1,
        max_latency: Duration::from_millis(40),
        ..JitterConfig::default()
    }));

    let pcmu: Vec<u8> = tone(160, 8_000, 600.0, 9_000.0)
        .iter()
        .map(|&sample| mulaw_encode(sample))
        .collect();
    let destination = relay.caller_addr(ip).expect("caller relay addr");
    for sequence in [1u16, 3] {
        let packet = rtp_packet(0, sequence, 160 * sequence as u32, &pcmu);
        caller
            .send_to(&packet, destination)
            .await
            .expect("send RTP");
    }

    let packets = collect(&callee, 3).await;
    assert_eq!(packets.len(), 3, "first, concealed and third packet");
    let sequences: Vec<u16> = packets.iter().map(|packet| sequence_of(packet)).collect();
    assert_eq!(sequences, vec![1, 2, 3]);
    assert!(packets
        .iter()
        .all(|packet| packet[1] & 0x7F == DEFAULT_OPUS_PAYLOAD_TYPE));

    let mut state = OpusState::new().expect("opus state");
    let mut pcm = Vec::new();
    state
        .decode(&packets[1][12..], &mut pcm)
        .expect("decode concealed packet");
    assert_eq!(pcm.len(), OPUS_FRAME_SAMPLES);
}
