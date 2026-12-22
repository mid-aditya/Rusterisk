use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_media::codec::{mulaw_encode, OpusState, OPUS_FRAME_SAMPLES};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler};
use tokio::net::UdpSocket;
use tokio::time::timeout;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup(codecs: &[&str]) -> SipHandler {
    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    let mut endpoint = Endpoint::new("ep-bob").with_aor("bob");
    endpoint.codecs = codecs.iter().map(|codec| codec.to_string()).collect();
    accounts.add_endpoint(endpoint).expect("endpoint");
    accounts.add_aor(Aor::new("bob", "ep-bob")).expect("aor");
    SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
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

fn audio_sdp(port: u16, formats: &str, rtpmap: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP {formats}\r\n\
         {rtpmap}\r\n"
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
        .find_map(|line| {
            let line = line.trim().strip_prefix("m=audio ")?;
            line.split_whitespace().next()?.parse().ok()
        })
        .expect("audio port")
}

fn audio_formats(body: &str) -> String {
    body.lines()
        .find_map(|line| {
            let line = line.trim().strip_prefix("m=audio ")?;
            let fields: Vec<&str> = line.split_whitespace().collect();
            Some(fields[2..].join(" "))
        })
        .expect("audio formats")
}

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
async fn offers_endpoint_codec_and_answers_caller_codec() {
    let handler = setup(&["opus"]);
    let caller = loopback(5300);
    let callee = loopback(5400);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = audio_sdp(
        caller_audio.local_addr().expect("addr").port(),
        "0",
        "a=rtpmap:0 PCMU/8000",
    );
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "bob", "call-codec", &offer), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    assert_eq!(forwarded.0, callee);
    let forwarded_body = String::from_utf8_lossy(&forwarded.1.body).to_string();
    assert_eq!(
        audio_formats(&forwarded_body),
        "111",
        "callee must be offered only its configured codec"
    );
    assert!(
        forwarded_body.contains("a=rtpmap:111 opus/48000"),
        "forwarded offer lost its rtpmap: {forwarded_body}"
    );

    let answer = audio_sdp(
        callee_audio.local_addr().expect("addr").port(),
        "111",
        "a=rtpmap:111 opus/48000/1",
    );
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-tag", &answer);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let answer_to_caller = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK to caller");
    let answer_text = String::from_utf8_lossy(&answer_to_caller.body).to_string();
    assert_eq!(
        audio_formats(&answer_text),
        "0",
        "caller must see its own codec in the answer"
    );
    assert!(!answer_text.to_ascii_lowercase().contains("opus"));
    let caller_relay_port = audio_port(&answer_text);

    let pcmu: Vec<u8> = tone(160, 8_000, 600.0, 9_000.0)
        .iter()
        .map(|&sample| mulaw_encode(sample))
        .collect();
    caller_audio
        .send_to(&rtp_packet(0, 1, 160, &pcmu), loopback(caller_relay_port))
        .await
        .expect("send PCMU");
    let mut buffer = [0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(1), callee_audio.recv_from(&mut buffer))
        .await
        .expect("callee audio timeout")
        .expect("callee audio recv");
    let forwarded_rtp = &buffer[..len];
    assert_eq!(
        forwarded_rtp[1] & 0x7F,
        111,
        "callee must receive the negotiated Opus payload type"
    );
    let mut state = OpusState::new().expect("opus state");
    let mut pcm = Vec::new();
    state
        .decode(&forwarded_rtp[12..], &mut pcm)
        .expect("decode transcoded Opus");
    assert_eq!(pcm.len(), OPUS_FRAME_SAMPLES);

    let mut reverse_state = OpusState::new().expect("opus state");
    let opus = reverse_state
        .encode(&tone(OPUS_FRAME_SAMPLES, 48_000, 600.0, 9_000.0))
        .expect("encode opus");
    let callee_relay_port = audio_port(&forwarded_body);
    callee_audio
        .send_to(&rtp_packet(111, 2, 0, &opus), loopback(callee_relay_port))
        .await
        .expect("send Opus");
    let (len, _) = timeout(Duration::from_secs(1), caller_audio.recv_from(&mut buffer))
        .await
        .expect("caller audio timeout")
        .expect("caller audio recv");
    assert_eq!(buffer[1] & 0x7F, 0, "caller must receive PCMU");
    assert_eq!(len - 12, 160);
}

#[tokio::test]
async fn keeps_offer_untouched_without_codec_preference() {
    let handler = setup(&[]);
    let caller = loopback(5500);
    let callee = loopback(5600);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = audio_sdp(
        caller_audio.local_addr().expect("addr").port(),
        "0 8",
        "a=rtpmap:8 PCMA/8000",
    );
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(caller, "bob", "call-passthrough", &offer),
                caller,
            )
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    let forwarded_body = String::from_utf8_lossy(&forwarded.1.body).to_string();
    assert_eq!(audio_formats(&forwarded_body), "0 8");
    assert!(forwarded_body.contains("a=rtpmap:8 PCMA/8000"));

    let answer = audio_sdp(
        callee_audio.local_addr().expect("addr").port(),
        "0",
        "a=rtpmap:0 PCMU/8000",
    );
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-tag", &answer);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let answer_text = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| String::from_utf8_lossy(&msg.body).to_string())
        .expect("200 OK to caller");
    assert_eq!(audio_formats(&answer_text), "0");

    let pcmu: Vec<u8> = tone(160, 8_000, 700.0, 9_000.0)
        .iter()
        .map(|&sample| mulaw_encode(sample))
        .collect();
    let packet = rtp_packet(0, 3, 320, &pcmu);
    caller_audio
        .send_to(&packet, loopback(audio_port(&answer_text)))
        .await
        .expect("send PCMU");
    let mut buffer = [0u8; 2048];
    let (len, _) = timeout(Duration::from_secs(1), callee_audio.recv_from(&mut buffer))
        .await
        .expect("callee audio timeout")
        .expect("callee audio recv");
    assert_eq!(&buffer[..len], packet.as_slice());
}
