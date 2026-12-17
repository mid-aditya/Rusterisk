use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use pbx_core::registry::Registry;
use pbx_media::srtp::{find_crypto_in_sdp, CryptoAttribute, SrtpContext, SrtpCryptoSuite};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler};
use tokio::net::UdpSocket;
use tokio::time::timeout;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup() -> SipHandler {
    let (registry, _events) = Registry::new();
    SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
}

fn register_user(handler: &SipHandler, user: &str, peer: SocketAddr) {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = handler.handle(raw.as_bytes(), peer);
    assert!(out.iter().any(|item| parse_message(&item.bytes)
        .ok()
        .is_some_and(|msg| msg.status_code() == Some(200))));
}

fn crypto(tag: u32, key_seed: u8) -> CryptoAttribute {
    CryptoAttribute {
        tag,
        suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
        key: (1..=30u8)
            .map(|value| value.wrapping_mul(key_seed))
            .collect(),
    }
}

fn multi_sdp(audio_port: u16, video_port: u16, audio: &CryptoAttribute) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {audio_port} RTP/AVP 0 8\r\n\
         a=rtcp:{}\r\n\
         {}\r\n\
         m=video {video_port} RTP/AVP 96\r\n\
         a=rtcp-mux\r\n\
         a=mid:video\r\n",
        audio_port + 1,
        audio.to_line()
    )
}

fn media_ports(body: &str) -> Vec<(String, u16)> {
    body.lines()
        .filter_map(|line| {
            let line = line.trim();
            if !line.starts_with("m=") {
                return None;
            }
            let mut fields = line.split_whitespace();
            let kind = fields.next()?.strip_prefix("m=")?.to_string();
            let port = fields.next()?.parse().ok()?;
            Some((kind, port))
        })
        .collect()
}

fn make_invite(caller: SocketAddr, target: &str, call_id: &str, body: &str) -> Vec<u8> {
    let contact = format!("<sip:alice@{caller}>");
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: {contact}\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn response_from_request(
    code: u16,
    reason: &str,
    request: &pbx_sip::SipMessage,
    to_tag: &str,
    body: &str,
) -> Vec<u8> {
    let via = request.header("Via").unwrap_or("");
    let from = request.header("From").unwrap_or("");
    let call_id = request.header("Call-ID").unwrap_or("");
    let cseq = request.header("CSeq").unwrap_or("1 INVITE");
    let to_base = request.header("To").unwrap_or("");
    let to = if to_base.contains(";tag=") {
        to_base.to_string()
    } else {
        format!("{to_base};tag={to_tag}")
    };
    format!(
        "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn rtp_packet(seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 0x00];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0, 160, 0x12, 0x34, 0x56, 0x78]);
    packet.extend_from_slice(payload);
    packet
}

#[tokio::test]
async fn rewrites_audio_and_video_m_lines_to_distinct_relay_streams() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let caller_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller video");
    let callee_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee video");
    let caller_audio_port = caller_audio.local_addr().expect("addr").port();
    let caller_video_port = caller_video.local_addr().expect("addr").port();

    let caller_attr = crypto(1, 1);
    let offer_sdp = multi_sdp(caller_audio_port, caller_video_port, &caller_attr);
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(caller, "bob", "call-multi", &offer_sdp),
                caller,
            )
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    assert_eq!(forwarded.0, callee);
    let forwarded_body = String::from_utf8_lossy(&forwarded.1.body).to_string();
    let callee_ports = media_ports(&forwarded_body);
    assert_eq!(callee_ports.len(), 2);
    assert_eq!(callee_ports[0].0, "audio");
    assert_eq!(callee_ports[1].0, "video");
    assert_ne!(callee_ports[0].1, callee_ports[1].1);
    assert_ne!(callee_ports[0].1, caller_audio_port);
    assert_ne!(callee_ports[1].1, caller_video_port);
    assert_ne!(
        callee_ports[0].1.wrapping_add(1),
        callee_ports[1].1,
        "audio RTCP port must not collide with the video relay port"
    );
    assert!(forwarded_body.contains(&format!(
        "a=rtcp:{} IN IP4 127.0.0.1",
        callee_ports[0].1 + 1
    )));
    assert!(forwarded_body.contains("a=rtcp-mux"));
    let callee_attr = find_crypto_in_sdp(&forwarded_body).expect("callee SDES crypto");
    assert_ne!(callee_attr.key, caller_attr.key);

    let callee_audio_port = callee_audio.local_addr().expect("addr").port();
    let callee_video_port = callee_video.local_addr().expect("addr").port();
    let answer_body = multi_sdp(callee_audio_port, callee_video_port, &callee_attr);
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-multi", &answer_body);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let answer = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK to caller");
    let answer_text = String::from_utf8_lossy(&answer.body).to_string();
    let caller_ports = media_ports(&answer_text);
    assert_eq!(caller_ports.len(), 2);
    assert_ne!(caller_ports[0].1, caller_ports[1].1);
    assert_ne!(caller_ports[0].1, callee_ports[0].1);
    assert_ne!(caller_ports[1].1, callee_ports[1].1);
    let answer_attr = find_crypto_in_sdp(&answer_text).expect("caller SDES answer crypto");
    assert_eq!(answer_attr, caller_attr);

    let mut caller_ctx = SrtpContext::from_sdes(&caller_attr).expect("caller ctx");
    let mut callee_ctx = SrtpContext::from_sdes(&callee_attr).expect("callee ctx");
    let audio_rtp = rtp_packet(1, b"audio-stream");
    let protected = caller_ctx.protect_rtp(&audio_rtp).expect("protect audio");
    caller_audio
        .send_to(&protected, loopback(caller_ports[0].1))
        .await
        .expect("send audio SRTP");
    let mut buffer = [0u8; 256];
    let (len, _) = timeout(Duration::from_secs(1), callee_audio.recv_from(&mut buffer))
        .await
        .expect("callee audio timeout")
        .expect("callee audio recv");
    let decrypted = callee_ctx
        .unprotect_rtp(&buffer[..len])
        .expect("callee audio decrypt");
    assert_eq!(decrypted, audio_rtp);

    let video_rtp = rtp_packet(2, b"video-stream");
    caller_video
        .send_to(&video_rtp, loopback(caller_ports[1].1))
        .await
        .expect("send video RTP");
    let (len, _) = timeout(Duration::from_secs(1), callee_video.recv_from(&mut buffer))
        .await
        .expect("callee video timeout")
        .expect("callee video recv");
    assert_eq!(&buffer[..len], video_rtp.as_slice());
}
