use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use pbx_media::codec::{mulaw_encode, Codec, PayloadCodec};
use pbx_media::playback::{AudioClip, Playlist};
use pbx_media::RtpRelay;
use tokio::net::UdpSocket;
use tokio::time::timeout;

async fn collect(socket: &UdpSocket, duration: Duration) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut buffer = [0u8; 512];
    loop {
        let received = timeout(duration, socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        packets.push(buffer[..len].to_vec());
    }
    packets
}

async fn collect_n(socket: &UdpSocket, count: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut buffer = [0u8; 512];
    while packets.len() < count {
        let received = timeout(Duration::from_secs(1), socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        packets.push(buffer[..len].to_vec());
    }
    packets
}

#[tokio::test]
async fn plays_playlist_toward_callee_and_finishes() {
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

    let clip = AudioClip::from_pcm(vec![1_000i16; 640], 8_000);
    let source = Playlist::from_clip(clip, false).play();
    let handle = relay
        .play(false, source, PayloadCodec::new(Codec::Pcmu, 0))
        .expect("playback handle");

    let packets = collect(&callee, Duration::from_millis(400)).await;
    assert_eq!(packets.len(), 4, "80 ms clip at 20 ms per frame");
    let expected = mulaw_encode(1_000);
    for packet in &packets {
        assert_eq!(packet[1] & 0x7F, 0, "PCMU payload type");
        assert_eq!(packet.len(), 12 + 160);
        assert!(packet[12..].iter().all(|&byte| byte == expected));
    }
    assert!(handle.is_finished(), "playback task ends with the clip");
}

#[tokio::test]
async fn stop_interrupts_looped_playback() {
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

    let clip = AudioClip::from_pcm(vec![500i16; 320], 8_000);
    let source = Playlist::from_clip(clip, true).play();
    let handle = relay
        .play(false, source, PayloadCodec::new(Codec::Pcma, 8))
        .expect("playback handle");

    let first = collect_n(&callee, 3).await;
    assert_eq!(first.len(), 3, "looped playback keeps streaming");
    handle.stop();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(handle.is_finished(), "stop aborts the playback task");
    let after = collect(&callee, Duration::from_millis(200)).await;
    assert!(after.is_empty(), "no packets after stop");
}
