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
    assert!(
        out.iter().any(|item| parse_message(&item.bytes)
            .ok()
            .is_some_and(|msg| msg.status_code() == Some(200))),
        "REGISTER must succeed"
    );
}

fn sdp(port: u16, crypto: Option<&CryptoAttribute>) -> String {
    let crypto = crypto
        .map(|attr| format!("{}\r\n", attr.to_line()))
        .unwrap_or_default();
    format!(
        "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\nm=audio {port} RTP/AVP 0 8\r\na=sendrecv\r\n{crypto}"
    )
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

fn audio_port(body: &str) -> u16 {
    body.lines()
        .find_map(|line| line.trim().strip_prefix("m=audio "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port| port.parse().ok())
        .expect("m=audio port")
}

fn rtp_packet(seq: u16, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![0x80, 0x00];
    packet.extend_from_slice(&seq.to_be_bytes());
    packet.extend_from_slice(&[0, 0, 0, 160, 0x12, 0x34, 0x56, 0x78]);
    packet.extend_from_slice(payload);
    packet
}

#[tokio::test]
async fn sdes_rewrites_leg_keys_and_relays_srtp_both_ways() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let caller_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller socket");
    let callee_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee socket");
    let caller_media_port = caller_sock.local_addr().expect("caller media").port();
    let callee_media_port = callee_sock.local_addr().expect("callee media").port();

    let caller_attr = CryptoAttribute {
        tag: 1,
        suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
        key: (1..=30u8).collect(),
    };
    let offer_sdp = sdp(caller_media_port, Some(&caller_attr));
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "bob", "call-sdes", &offer_sdp), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    assert_eq!(forwarded.0, callee);
    let forwarded_body = String::from_utf8_lossy(&forwarded.1.body).to_string();
    let relay_to_callee = loopback(audio_port(&forwarded_body));
    let callee_attr = find_crypto_in_sdp(&forwarded_body).expect("callee SDES crypto");
    assert_eq!(callee_attr.tag, caller_attr.tag);
    assert_eq!(callee_attr.suite, caller_attr.suite);
    assert_ne!(
        callee_attr.key, caller_attr.key,
        "callee leg needs a fresh key"
    );

    let answer_body = sdp(callee_media_port, Some(&callee_attr));
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-sdes", &answer_body);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let answer = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK to caller");
    let answer_text = String::from_utf8_lossy(&answer.body).to_string();
    let relay_to_caller = loopback(audio_port(&answer_text));
    assert_ne!(relay_to_caller, relay_to_callee);
    let answer_attr = find_crypto_in_sdp(&answer_text).expect("caller SDES answer crypto");
    assert_eq!(answer_attr, caller_attr, "answer restores caller key");

    let mut caller_ctx = SrtpContext::from_sdes(&caller_attr).expect("caller context");
    let mut callee_ctx = SrtpContext::from_sdes(&callee_attr).expect("callee context");

    let caller_rtp = rtp_packet(1, b"caller-secret");
    let caller_srtp = caller_ctx.protect_rtp(&caller_rtp).expect("protect caller");
    caller_sock
        .send_to(&caller_srtp, relay_to_caller)
        .await
        .expect("send caller SRTP");
    let mut buffer = [0u8; 256];
    let (len, _) = timeout(Duration::from_secs(1), callee_sock.recv_from(&mut buffer))
        .await
        .expect("callee timeout")
        .expect("callee receive");
    assert_ne!(&buffer[..len], caller_rtp.as_slice());
    let decrypted = callee_ctx
        .unprotect_rtp(&buffer[..len])
        .expect("callee decrypt");
    assert_eq!(decrypted, caller_rtp);

    let callee_rtp = rtp_packet(2, b"callee-secret");
    let callee_srtp = callee_ctx.protect_rtp(&callee_rtp).expect("protect callee");
    callee_sock
        .send_to(&callee_srtp, relay_to_callee)
        .await
        .expect("send callee SRTP");
    let (len, _) = timeout(Duration::from_secs(1), caller_sock.recv_from(&mut buffer))
        .await
        .expect("caller timeout")
        .expect("caller receive");
    assert_ne!(&buffer[..len], callee_rtp.as_slice());
    let decrypted = caller_ctx
        .unprotect_rtp(&buffer[..len])
        .expect("caller decrypt");
    assert_eq!(decrypted, callee_rtp);
}
