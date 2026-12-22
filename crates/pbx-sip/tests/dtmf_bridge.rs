use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_media::dtmf::{DtmfDigit, TelephoneEvent};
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

fn sdp(port: u16, formats: &str, extra: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP {formats}\r\n\
         {extra}\r\n"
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

fn make_info(
    peer: SocketAddr,
    call_id: &str,
    from_tag: &str,
    to_tag: &str,
    cseq: u32,
    content_type: &str,
    body: &str,
) -> Vec<u8> {
    format!(
        "INFO sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:peer@localhost>;tag={from_tag}\r\n\
         To: <sip:peer@localhost>;tag={to_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} INFO\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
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

async fn recv_telephone_events(socket: &UdpSocket, expected_type: u8) -> Vec<TelephoneEvent> {
    let mut events = Vec::new();
    let mut buffer = [0u8; 256];
    loop {
        let received = timeout(Duration::from_millis(600), socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        assert!(len >= 16, "short telephone-event packet");
        assert_eq!(buffer[1] & 0x7F, expected_type);
        events.push(TelephoneEvent::decode(&buffer[12..len]).expect("telephone-event"));
    }
    events
}

const DTMF_OFFER: &str =
    "a=rtpmap:111 opus/48000/2\r\na=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16";

#[tokio::test]
async fn negotiates_telephone_event_and_bridges_info_to_rfc4733() {
    let handler = setup(&["opus"]);
    let caller = loopback(5700);
    let callee = loopback(5800);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = sdp(
        caller_audio.local_addr().expect("addr").port(),
        "0 101",
        "a=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16",
    );
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "bob", "call-dtmf", &offer), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    let forwarded_body = String::from_utf8_lossy(&forwarded.1.body).to_string();
    assert_eq!(audio_formats(&forwarded_body), "111 101");
    assert!(forwarded_body.contains("a=rtpmap:101 telephone-event/8000"));
    assert!(forwarded_body.contains("a=fmtp:101 0-16"));

    let answer = sdp(
        callee_audio.local_addr().expect("addr").port(),
        "111 101",
        DTMF_OFFER,
    );
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-tag", &answer);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let answer_text = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| String::from_utf8_lossy(&msg.body).to_string())
        .expect("200 OK to caller");
    assert_eq!(audio_formats(&answer_text), "0 101");
    assert!(answer_text.contains("a=rtpmap:101 telephone-event/8000"));

    let info = make_info(
        caller,
        "call-dtmf",
        "caller-tag",
        "server-tag",
        2,
        "application/dtmf-relay",
        "Signal=5\r\nDuration=120\r\n",
    );
    let out = parse_outbound(&handler.handle(&info, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(
        !out.iter()
            .any(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Info)),
        "INFO must be consumed once bridged to RTP"
    );

    let events = recv_telephone_events(&callee_audio, 101).await;
    assert!(events.len() >= 3, "expected RFC 4733 burst");
    assert_eq!(events[0].digit(), Some(DtmfDigit::D5));
    let last = events.last().expect("last event");
    assert!(last.end);
    assert_eq!(last.duration, 120 * 8);
}

#[tokio::test]
async fn bridges_callee_info_back_to_the_caller() {
    let handler = setup(&["opus"]);
    let caller = loopback(5900);
    let callee = loopback(6000);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = sdp(
        caller_audio.local_addr().expect("addr").port(),
        "0 101",
        "a=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16",
    );
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(caller, "bob", "call-dtmf-back", &offer),
                caller,
            )
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    let answer = sdp(
        callee_audio.local_addr().expect("addr").port(),
        "111 101",
        DTMF_OFFER,
    );
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-tag", &answer);
    let _ = handler.handle_with_media(&ok, callee).await;

    let info = make_info(
        callee,
        "call-dtmf-back",
        "callee-tag",
        "caller-tag",
        2,
        "application/dtmf",
        "9",
    );
    let out = parse_outbound(&handler.handle(&info, callee));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.status_code() == Some(200)));
    assert!(
        !out.iter()
            .any(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Info)),
        "INFO must be consumed once bridged to RTP"
    );

    let events = recv_telephone_events(&caller_audio, 101).await;
    assert!(events.len() >= 3);
    assert_eq!(events[0].digit(), Some(DtmfDigit::D9));
}

#[tokio::test]
async fn forwards_info_when_telephone_event_is_not_negotiated() {
    let handler = setup(&[]);
    let caller = loopback(6100);
    let callee = loopback(6200);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = sdp(
        caller_audio.local_addr().expect("addr").port(),
        "0 101",
        "a=rtpmap:101 telephone-event/8000\r\na=fmtp:101 0-16",
    );
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "bob", "call-dtmf-fwd", &offer), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    let answer = sdp(callee_audio.local_addr().expect("addr").port(), "0", "");
    let ok = response_from_request(200, "OK", &forwarded.1, "callee-tag", &answer);
    let _ = handler.handle_with_media(&ok, callee).await;

    let info = make_info(
        caller,
        "call-dtmf-fwd",
        "caller-tag",
        "server-tag",
        2,
        "application/dtmf-relay",
        "Signal=1\r\nDuration=160\r\n",
    );
    let out = parse_outbound(&handler.handle(&info, caller));
    let forwarded_info = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Info))
        .map(|(addr, _)| *addr);
    assert_eq!(forwarded_info, Some(callee));
}
