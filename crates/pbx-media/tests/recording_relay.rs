use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use pbx_media::codec::{
    mulaw_encode, Codec, OpusState, PayloadCodec, DEFAULT_OPUS_PAYLOAD_TYPE, OPUS_FRAME_SAMPLES,
    OPUS_SAMPLE_RATE,
};
use pbx_media::recording::RecordingMode;
use pbx_media::RtpRelay;
use tokio::net::UdpSocket;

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

#[tokio::test]
async fn records_both_legs_into_a_stereo_wav() {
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

    let path = std::env::temp_dir().join(format!("rusterisk-call-{}.wav", fastrand::u64(..)));
    let handle = relay
        .record(
            &path,
            RecordingMode::Stereo,
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Opus, DEFAULT_OPUS_PAYLOAD_TYPE),
        )
        .expect("recording handle");
    assert!(handle.is_active());

    let pcmu: Vec<u8> = tone(160, 8_000, 600.0, 9_000.0)
        .iter()
        .map(|&sample| mulaw_encode(sample))
        .collect();
    let mut opus = OpusState::new().expect("opus state");
    let opus_payload = opus
        .encode(&tone(OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE, 600.0, 9_000.0))
        .expect("encode");
    let caller_relay = relay.caller_addr(ip).expect("caller relay addr");
    let callee_relay = relay.callee_addr(ip).expect("callee relay addr");
    for sequence in 1..=3u16 {
        caller
            .send_to(
                &rtp_packet(0, sequence, 160 * sequence as u32, &pcmu),
                caller_relay,
            )
            .await
            .expect("send caller media");
        callee
            .send_to(
                &rtp_packet(
                    DEFAULT_OPUS_PAYLOAD_TYPE,
                    sequence,
                    960 * sequence as u32,
                    &opus_payload,
                ),
                callee_relay,
            )
            .await
            .expect("send callee media");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    handle.stop();
    assert!(!handle.is_active());

    let mut reader = hound::WavReader::open(&path).expect("recorded wav");
    let spec = reader.spec();
    assert_eq!(spec.channels, 2);
    assert_eq!(spec.sample_rate, 8_000);
    let samples: Vec<i16> = reader
        .samples::<i16>()
        .map(|sample| sample.expect("sample"))
        .collect();
    assert!(
        samples.len() >= 320,
        "expected recorded frames, got {} samples",
        samples.len()
    );
    assert_eq!(samples.len() % 2, 0);
    let left: Vec<i16> = samples.iter().step_by(2).copied().collect();
    let right: Vec<i16> = samples.iter().skip(1).step_by(2).copied().collect();
    assert!(left.iter().any(|&sample| sample != 0), "caller audio");
    assert!(right.iter().any(|&sample| sample != 0), "callee audio");
    let _ = std::fs::remove_file(path);
}
