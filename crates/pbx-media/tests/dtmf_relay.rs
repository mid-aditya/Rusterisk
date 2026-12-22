use std::net::{IpAddr, Ipv4Addr};

use pbx_media::codec::{Codec, PayloadCodec};
use pbx_media::dtmf::{duration_units, DtmfDigit, TelephoneEvent};
use pbx_media::RtpRelay;
use tokio::net::UdpSocket;
use tokio::time::{timeout, Duration};

fn rtp_packet(payload_type: u8, sequence: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, payload_type];
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&1_600u32.to_be_bytes());
    packet.extend_from_slice(&[0x12, 0x34, 0x56, 0x78]);
    packet.extend_from_slice(payload);
    packet
}

#[tokio::test]
async fn injects_rfc4733_dtmf_toward_the_requested_leg() {
    let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller socket");
    let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee socket");
    let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .expect("relay");
    relay.set_peer(true, caller.local_addr().expect("caller addr"));
    relay.set_peer(false, callee.local_addr().expect("callee addr"));
    relay.set_dtmf_at(0, Some(101), Some(102));

    assert!(relay.send_dtmf_at(0, true, DtmfDigit::D5, 100));
    let mut events = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        let received = timeout(Duration::from_millis(400), caller.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        assert_eq!(buffer[1] & 0x7F, 101, "caller DTMF payload type");
        events.push(TelephoneEvent::decode(&buffer[12..len]).expect("telephone-event"));
    }
    assert!(events.len() >= 3, "expected a burst, got {}", events.len());
    assert_eq!(events[0].digit(), Some(DtmfDigit::D5));
    assert_eq!(events[0].duration, duration_units(20));
    let last = events.last().expect("last event");
    assert!(last.end, "final packet carries the end bit");
    assert_eq!(last.duration, duration_units(100));
}

#[tokio::test]
async fn rewrites_telephone_event_payload_type_between_legs() {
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
            Some(PayloadCodec::new(Codec::Opus, 111)),
        )
        .expect("codecs");
    relay.set_dtmf_at(0, Some(101), Some(102));

    let event = TelephoneEvent::new(DtmfDigit::Hash, duration_units(60));
    let packet = rtp_packet(101, 9, &event.encode());
    caller
        .send_to(&packet, relay.caller_addr(ip).expect("caller relay addr"))
        .await
        .expect("send DTMF");
    let mut buffer = [0u8; 256];
    let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
        .await
        .expect("callee DTMF timeout")
        .expect("callee DTMF recv");
    assert_eq!(buffer[1] & 0x7F, 102, "callee DTMF payload type");
    assert_eq!(&buffer[12..len], event.encode());
}
