use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_media::codec::mulaw_encode;
use pbx_media::CaptureManager;
use pbx_sip::message::{new_branch, parse_message};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use tokio::net::UdpSocket;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rusterisk-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn sdp(port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0\r\n"
    )
}

fn make_invite(caller: SocketAddr, target: &str, call_id: &str, body: &str) -> Vec<u8> {
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn media_port(body: &str) -> u16 {
    body.lines()
        .find_map(|line| line.trim().strip_prefix("m=audio "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port| port.parse().ok())
        .expect("m=audio port")
}

#[tokio::test]
async fn handler_attaches_rtp_capture_per_call_id() {
    let dir = temp_dir("handler-capture");
    let wav_path = dir.join("hello.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&wav_path, spec).expect("wav writer");
    for _ in 0..320 {
        writer.write_sample(1_000i16).expect("sample");
    }
    writer.finalize().expect("finalize wav");

    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    accounts
        .add_endpoint(Endpoint::new("ep-alice").with_aor("alice"))
        .expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
    let dialplan =
        Parser::new("[internal]\nexten => 700,1,Answer()\nsame => n,Playback(hello)\n".to_string())
            .parse()
            .expect("dialplan parses");
    let capture = Arc::new(CaptureManager::new(&dir, false, true).expect("capture"));
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
    .with_dialplan(dialplan)
    .with_dialplan_options(DialplanOptions {
        default_context: "internal".to_string(),
        sound_dir: Some(dir.clone()),
        recordings_dir: None,
    })
    .with_capture(capture.clone());

    let caller = loopback(5705);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out: Vec<(SocketAddr, pbx_sip::SipMessage)> = handler
        .handle_with_media(&make_invite(caller, "700", "call-capture", &offer), caller)
        .await
        .iter()
        .map(|item: &Outbound| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect();
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK");
    let relay_audio = loopback(media_port(&String::from_utf8_lossy(&ok.body)));

    let mut packet = vec![0x80, 0x00, 0x00, 0x01, 0, 0, 0, 160, 0x11, 0x22, 0x33, 0x44];
    packet.extend((0..160).map(|_| mulaw_encode(2_222)));
    caller_audio
        .send_to(&packet, relay_audio)
        .await
        .expect("send caller RTP");
    tokio::time::sleep(Duration::from_millis(100)).await;
    capture.close_call("call-capture");

    let bytes = std::fs::read(capture.call_file("call-capture")).expect("pcap file");
    assert_eq!(&bytes[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
    assert!(bytes.windows(packet.len()).any(|window| window == packet));
    let _ = std::fs::remove_dir_all(dir);
}
