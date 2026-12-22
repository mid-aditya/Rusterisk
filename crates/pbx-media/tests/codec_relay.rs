use pbx_media::codec::{
    mulaw_encode, Codec, OpusState, PayloadCodec, DEFAULT_OPUS_PAYLOAD_TYPE, OPUS_FRAME_SAMPLES,
    OPUS_SAMPLE_RATE,
};
use pbx_media::RtpRelay;
use std::net::{IpAddr, Ipv4Addr};
use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

fn tone(samples: usize, rate: u32, frequency: f64, amplitude: f64) -> Vec<i16> {
    (0..samples)
        .map(|index| {
            let phase = 2.0 * std::f64::consts::PI * frequency * index as f64 / rate as f64;
            (phase.sin() * amplitude) as i16
        })
        .collect()
}

fn rtp_packet(payload_type: u8, sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, payload_type];
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    packet.extend_from_slice(payload);
    packet
}

fn timestamp_of(packet: &[u8]) -> u32 {
    u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]])
}

#[tokio::test]
async fn relay_transcodes_pcmu_to_opus() {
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

    let pcmu: Vec<u8> = tone(160, 8_000, 600.0, 9_000.0)
        .iter()
        .map(|&sample| mulaw_encode(sample))
        .collect();
    let packet = rtp_packet(0, 7, 1_600, &pcmu);
    caller
        .send_to(&packet, relay.caller_addr(ip).expect("caller relay addr"))
        .await
        .expect("send PCMU");

    let mut buffer = [0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
        .await
        .expect("callee timeout")
        .expect("callee recv");
    let forwarded = &buffer[..len];
    assert_eq!(forwarded[1] & 0x7F, DEFAULT_OPUS_PAYLOAD_TYPE);
    assert_eq!(&forwarded[2..4], &packet[2..4]);
    assert_eq!(timestamp_of(forwarded), 1_600);
    assert_ne!(&forwarded[12..], pcmu.as_slice());

    let mut state = OpusState::new().expect("opus state");
    let mut pcm = Vec::new();
    state.decode(&forwarded[12..], &mut pcm).expect("decode");
    assert_eq!(pcm.len(), OPUS_FRAME_SAMPLES);
}

#[tokio::test]
async fn relay_transcodes_opus_back_to_pcmu() {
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

    let mut state = OpusState::new().expect("opus state");
    let opus = state
        .encode(&tone(OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE, 600.0, 9_000.0))
        .expect("encode");
    let packet = rtp_packet(DEFAULT_OPUS_PAYLOAD_TYPE, 3, 0, &opus);
    callee
        .send_to(&packet, relay.callee_addr(ip).expect("callee relay addr"))
        .await
        .expect("send Opus");

    let mut buffer = [0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(1), caller.recv_from(&mut buffer))
        .await
        .expect("caller timeout")
        .expect("caller recv");
    let forwarded = &buffer[..len];
    assert_eq!(forwarded[1] & 0x7F, 0);
    assert_eq!(&forwarded[2..4], &packet[2..4]);
    assert_eq!(timestamp_of(forwarded), 0);
    assert_eq!(forwarded.len(), 12 + 160);
}

#[tokio::test]
async fn relay_forwards_untouched_when_codecs_match() {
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
            Some(PayloadCodec::new(Codec::Pcmu, 0)),
        )
        .expect("codecs");

    let packet = rtp_packet(0, 9, 42, b"opaque-media-bytes");
    caller
        .send_to(&packet, relay.caller_addr(ip).expect("caller relay addr"))
        .await
        .expect("send");

    let mut buffer = [0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
        .await
        .expect("callee timeout")
        .expect("callee recv");
    assert_eq!(&buffer[..len], packet.as_slice());
}
