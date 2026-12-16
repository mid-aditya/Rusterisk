//! Permanent handler-level integration scenarios for the SIP dispatcher.
//!
//! All 20 scenarios exercise the two-leg B2BUA handler, parser, in-dialog
//! dispatcher, and digest authentication. Scenario 19 covers anti-hijack
//! behavior on re-REGISTER from a new address.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use md5::Md5;
use pbx_core::accounts::{Aor, Auth, Endpoint, EndpointStore};
use pbx_core::events::Event;
use pbx_core::registry::Registry;
use pbx_sip::digest::parse_challenge;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{parameter, Outbound, SipHandler};
use sha2::Digest as _;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup() -> (SipHandler, tokio::sync::broadcast::Receiver<Event>) {
    let (registry, events) = Registry::new();
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    );
    (handler, events)
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|o| {
            let msg = parse_message(&o.bytes).expect("outbound SIP datagram must parse");
            (o.addr, msg)
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn raw_request(
    method: &str,
    uri: &str,
    from: &str,
    to: &str,
    call_id: &str,
    cseq: u32,
    contact: Option<&str>,
    extra: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let mut s = String::new();
    s.push_str(&format!("{method} {uri} SIP/2.0\r\n"));
    s.push_str(&format!(
        "Via: SIP/2.0/UDP 127.0.0.1:5100;branch={}\r\n",
        new_branch()
    ));
    s.push_str(&format!(
        "From: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq} {method}\r\nMax-Forwards: 70\r\n"
    ));
    if let Some(contact) = contact {
        s.push_str(&format!("Contact: {contact}\r\n"));
    }
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.push_str(body);
    s.into_bytes()
}

fn register_user(
    handler: &SipHandler,
    user: &str,
    peer: SocketAddr,
    expires: u32,
) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: {expires}\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    parse_outbound(&handler.handle(raw.as_bytes(), peer))
}

fn make_invite(caller: SocketAddr, target: &str, call_id: &str, sdp: &str) -> Vec<u8> {
    let contact = format!("<sip:alice@{caller}>");
    let extra: Vec<(&str, &str)> = if sdp.is_empty() {
        Vec::new()
    } else {
        vec![("Content-Type", "application/sdp")]
    };
    raw_request(
        "INVITE",
        &format!("sip:{target}@localhost"),
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:{target}@localhost>"),
        call_id,
        1,
        Some(contact.as_str()),
        &extra,
        sdp,
    )
}

fn response_from_request(
    code: u16,
    reason: &str,
    request: &pbx_sip::SipMessage,
    to_tag: &str,
    extra: &[(&str, &str)],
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
    let mut s = format!(
        "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\n"
    );
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.push_str(body);
    s.into_bytes()
}

fn invite_flow(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> pbx_sip::SipMessage {
    register_user(handler, "bob", callee, 300);
    let out = parse_outbound(&handler.handle(&make_invite(caller, "bob", call_id, ""), caller));
    out.into_iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg)
        .expect("INVITE should be forwarded to the registered callee")
}

fn establish_call(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> pbx_sip::SipMessage {
    let forwarded = invite_flow(handler, caller, callee, call_id);
    let ok = response_from_request(200, "OK", &forwarded, &format!("callee-{call_id}"), &[], "");
    let out = parse_outbound(&handler.handle(&ok, callee));
    out.into_iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg)
        .expect("200 OK should be forwarded to the caller")
}

fn caller_facing_tag(ok: &pbx_sip::SipMessage) -> String {
    parameter(ok.header("To").expect("To header"), "tag").expect("To tag")
}

const OFFER_SDP: &str = "v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=-\r\nc=IN IP4 192.0.2.10\r\nt=0 0\r\nm=audio 40000 RTP/AVP 0 8\r\na=sendrecv\r\n";
const ANSWER_SDP: &str = "v=0\r\no=- 2 2 IN IP4 192.0.2.20\r\ns=-\r\nc=IN IP4 192.0.2.20\r\nt=0 0\r\nm=audio 40002 RTP/AVP 0\r\na=sendrecv\r\n";

#[test]
fn scenario_01_register_succeeds_and_returns_contact() {
    let (handler, _events) = setup();
    let peer = loopback(5200);
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=reg-1\r\n\
         To: <sip:alice@localhost>\r\n\
         Call-ID: reg-1\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:alice@{peer}>\r\n\
         Expires: 120\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    let (addr, resp) = out.first().expect("REGISTER response");
    assert_eq!(*addr, peer);
    assert_eq!(resp.status_code(), Some(200));
    assert_eq!(resp.header("Expires"), Some("120"));
    assert!(resp
        .header("Contact")
        .unwrap_or("")
        .contains(&peer.to_string()));
}

#[test]
fn scenario_02_register_expires_zero_unregisters() {
    let (handler, _events) = setup();
    let peer = loopback(5200);
    register_user(&handler, "alice", peer, 300);

    let out = register_user(&handler, "alice", peer, 0);
    let resp = &out.first().expect("unregister response").1;
    assert_eq!(resp.status_code(), Some(200));
    assert_eq!(resp.header("Expires"), Some("0"));

    let invite = parse_outbound(&handler.handle(
        &make_invite(loopback(5100), "alice", "call-after-unreg", ""),
        loopback(5100),
    ));
    assert!(invite.iter().any(|(_, msg)| msg.status_code() == Some(404)));
}

#[test]
fn scenario_03_options_returns_200_with_allow() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let raw = raw_request(
        "OPTIONS",
        "sip:localhost",
        "<sip:alice@localhost>;tag=opt-1",
        "<sip:localhost>",
        "opt-call",
        1,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&raw, caller));
    let (addr, resp) = out.first().expect("OPTIONS response");
    assert_eq!(*addr, caller);
    assert_eq!(resp.status_code(), Some(200));
    let allow = resp.header("Allow").unwrap_or("");
    assert!(allow.contains("INVITE"));
    assert!(allow.contains("REGISTER"));
}

#[test]
fn scenario_04_invite_unknown_extension_returns_404() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let out =
        parse_outbound(&handler.handle(&make_invite(caller, "9999", "call-unknown", ""), caller));
    let (addr, resp) = out.first().expect("404 response");
    assert_eq!(*addr, caller);
    assert_eq!(resp.status_code(), Some(404));
}

#[test]
fn scenario_05_invite_known_extension_gets_100_trying() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee, 300);

    let out =
        parse_outbound(&handler.handle(&make_invite(caller, "bob", "call-trying", ""), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(100)));
}

#[test]
fn scenario_06_invite_forwarded_to_registered_callee() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee, 300);

    let out =
        parse_outbound(&handler.handle(&make_invite(caller, "bob", "call-forward", ""), caller));
    let (addr, fwd) = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg))
        .expect("forwarded INVITE");
    assert_eq!(addr, callee);
    assert!(fwd.header("Via").is_some());
    assert!(fwd.header("Record-Route").is_some());
    assert!(fwd.header("From").unwrap_or("").contains(";tag="));
}

#[test]
fn scenario_07_ringing_180_from_callee_forwarded_to_caller() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let forwarded = invite_flow(&handler, caller, callee, "call-180");

    let ringing = response_from_request(180, "Ringing", &forwarded, "callee-180", &[], "");
    let out = parse_outbound(&handler.handle(&ringing, callee));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(180)));
}

#[test]
fn scenario_08_answer_200_from_callee_forwarded_to_caller() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let forwarded = invite_flow(&handler, caller, callee, "call-200");

    let ok = response_from_request(200, "OK", &forwarded, "callee-200", &[], "");
    let out = parse_outbound(&handler.handle(&ok, callee));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[tokio::test]
async fn scenario_09_invite_sdp_offer_rewritten_to_relay() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee, 300);

    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "bob", "call-offer", OFFER_SDP), caller)
            .await,
    );
    let (addr, fwd) = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg))
        .expect("forwarded INVITE");
    assert_eq!(addr, callee);
    let body = String::from_utf8_lossy(&fwd.body);
    assert!(
        body.contains("c=IN IP4 127.0.0.1"),
        "SDP not rewritten: {body}"
    );
    let audio_port = body
        .lines()
        .find_map(|l| l.strip_prefix("m=audio "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|p| p.parse::<u16>().ok())
        .expect("m=audio port");
    assert_ne!(audio_port, 40000, "offer port should be relay port");
}

#[tokio::test]
async fn scenario_10_answer_sdp_rewritten_to_relay() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee, 300);

    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(caller, "bob", "call-answer-sdp", OFFER_SDP),
                caller,
            )
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .expect("forwarded INVITE");

    let ok = response_from_request(
        200,
        "OK",
        &forwarded,
        "callee-answer-sdp",
        &[("Content-Type", "application/sdp")],
        ANSWER_SDP,
    );
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let (addr, resp) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(addr, msg)| (*addr, msg))
        .expect("200 OK forwarded to caller");
    assert_eq!(addr, caller);
    let body = String::from_utf8_lossy(&resp.body);
    assert!(
        body.contains("c=IN IP4 127.0.0.1"),
        "SDP not rewritten: {body}"
    );
}

#[test]
fn scenario_11_ack_forwarded_to_callee() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok = establish_call(&handler, caller, callee, "call-ack");
    let to_tag = caller_facing_tag(&ok);

    let ack = raw_request(
        "ACK",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-ack",
        1,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&ack, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Ack)));
}

#[test]
fn scenario_12_bye_returns_200_and_forwards_to_callee() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok = establish_call(&handler, caller, callee, "call-bye");
    let to_tag = caller_facing_tag(&ok);

    let bye = raw_request(
        "BYE",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-bye",
        2,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Bye)));
}

#[test]
fn scenario_13_cancel_returns_200_and_487() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    invite_flow(&handler, caller, callee, "call-cancel");

    let cancel = raw_request(
        "CANCEL",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        "<sip:bob@localhost>",
        "call-cancel",
        1,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&cancel, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(487)));
}

#[test]
fn scenario_14_info_dtmf_returns_200_and_emits_event() {
    let (handler, mut events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok = establish_call(&handler, caller, callee, "call-info");
    let to_tag = caller_facing_tag(&ok);

    let body = "Signal=5\r\nDuration=100\r\n";
    let info = raw_request(
        "INFO",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-info",
        2,
        None,
        &[("Content-Type", "application/dtmf-relay")],
        body,
    );
    let out = parse_outbound(&handler.handle(&info, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));

    let mut got_dtmf = false;
    while let Ok(event) = events.try_recv() {
        if let Event::DtmfReceived { digit, .. } = event {
            if digit == '5' {
                got_dtmf = true;
            }
        }
    }
    assert!(got_dtmf, "DTMF event should be emitted");
}

#[test]
fn scenario_15_update_returns_200_with_sdp_answer() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok = establish_call(&handler, caller, callee, "call-update");
    let to_tag = caller_facing_tag(&ok);

    let update = raw_request(
        "UPDATE",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-update",
        2,
        None,
        &[("Content-Type", "application/sdp")],
        OFFER_SDP,
    );
    let out = parse_outbound(&handler.handle(&update, caller));
    let (_, resp) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .expect("200 OK to UPDATE");
    assert!(resp
        .header("Content-Type")
        .unwrap_or("")
        .contains("application/sdp"));
    assert!(String::from_utf8_lossy(&resp.body).contains("m=audio"));
}

#[test]
fn scenario_16_prack_returns_200() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let forwarded = invite_flow(&handler, caller, callee, "call-prack");

    let progress = response_from_request(
        183,
        "Session Progress",
        &forwarded,
        "callee-prack",
        &[("Require", "100rel"), ("RSeq", "1")],
        "",
    );
    let out = parse_outbound(&handler.handle(&progress, callee));
    let (_, forwarded_progress) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(183))
        .expect("183 forwarded to caller");
    let to_tag =
        parameter(forwarded_progress.header("To").expect("To header"), "tag").expect("To tag");

    let prack = raw_request(
        "PRACK",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-prack",
        2,
        None,
        &[("RSeq", "1"), ("RAck", "1 1 INVITE")],
        "",
    );
    let out = parse_outbound(&handler.handle(&prack, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[test]
fn scenario_17_reinvite_hold_returns_200_answer() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok = establish_call(&handler, caller, callee, "call-reinvite");
    let to_tag = caller_facing_tag(&ok);

    let hold_sdp = OFFER_SDP.replace("a=sendrecv", "a=sendonly");
    let reinvite = raw_request(
        "INVITE",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-reinvite",
        2,
        Some(&format!("<sip:alice@{caller}>")),
        &[("Content-Type", "application/sdp")],
        &hold_sdp,
    );
    let out = parse_outbound(&handler.handle(&reinvite, caller));
    let (_, resp) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .expect("200 OK to re-INVITE");
    let body = String::from_utf8_lossy(&resp.body);
    assert!(
        body.contains("a=recvonly"),
        "hold answer SDP missing: {body}"
    );
}

#[test]
fn scenario_18_refer_returns_202_and_invites_target() {
    let (handler, _events) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let carol = loopback(5300);
    register_user(&handler, "carol", carol, 300);
    let ok = establish_call(&handler, caller, callee, "call-refer");
    let to_tag = caller_facing_tag(&ok);

    let refer = raw_request(
        "REFER",
        "sip:bob@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:bob@localhost>;tag={to_tag}"),
        "call-refer",
        2,
        None,
        &[("Refer-To", "<sip:carol@localhost>"), ("Refer-Sub", "true")],
        "",
    );
    let out = parse_outbound(&handler.handle(&refer, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(202)));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == carol && msg.method() == Some(&Method::Invite)));
}

#[test]
fn scenario_19_register_from_other_address_requires_auth() {
    let (registry, _events) = Registry::new();
    let store = EndpointStore::new();
    store
        .add_auth(Auth::new("auth-alice", "alice", "secret").with_realm("localhost"))
        .unwrap();
    store
        .add_endpoint(
            Endpoint::new("ep-alice")
                .with_aor("alice")
                .with_auth("auth-alice"),
        )
        .unwrap();
    store.add_aor(Aor::new("alice", "ep-alice")).unwrap();
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(store);

    let caller = loopback(5100);
    let original_peer = loopback(5200);
    let attacker = loopback(5400);
    let uri = "sip:127.0.0.1:5060";

    let initial = format!(
        "REGISTER {uri} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {original_peer};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=reg-alice\r\n\
         To: <sip:alice@localhost>\r\n\
         Call-ID: reg-alice\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:alice@{original_peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = parse_outbound(&handler.handle(initial.as_bytes(), original_peer));
    let resp = &out.first().expect("challenge response").1;
    assert_eq!(resp.status_code(), Some(401));
    let challenge = parse_challenge(
        resp.header("WWW-Authenticate")
            .expect("WWW-Authenticate present"),
    )
    .expect("valid challenge");
    let ha1 = hex::encode(Md5::digest(
        format!("alice:{}:secret", challenge.realm).as_bytes(),
    ));
    let ha2 = hex::encode(Md5::digest(format!("REGISTER:{uri}").as_bytes()));
    let digest = hex::encode(Md5::digest(
        format!("{ha1}:{}:00000001:cnonce-19:auth:{ha2}", challenge.nonce).as_bytes(),
    ));
    let auth = format!(
        "Digest username=\"alice\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", \
         response=\"{digest}\", algorithm=MD5, qop=auth, nc=00000001, cnonce=\"cnonce-19\"",
        challenge.realm, challenge.nonce
    );
    let authenticated = format!(
        "REGISTER {uri} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {original_peer};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=reg-alice\r\n\
         To: <sip:alice@localhost>\r\n\
         Call-ID: reg-alice\r\n\
         CSeq: 2 REGISTER\r\n\
         Contact: <sip:alice@{original_peer}>\r\n\
         Expires: 300\r\n\
         Authorization: {auth}\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = parse_outbound(&handler.handle(authenticated.as_bytes(), original_peer));
    assert_eq!(
        out.first()
            .expect("authenticated REGISTER response")
            .1
            .status_code(),
        Some(200)
    );

    let raw = format!(
        "REGISTER {uri} SIP/2.0\r\n\
         Via: SIP/2.0/UDP {attacker};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=attacker\r\n\
         To: <sip:alice@localhost>\r\n\
         Call-ID: reg-attacker\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:alice@{attacker}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), attacker));
    let status = out.first().expect("REGISTER response").1.status_code();
    assert!(
        status == Some(401) || status == Some(403),
        "unauthenticated re-REGISTER from new address should be rejected, got {status:?}"
    );

    let contact = format!("<sip:carol@{caller}>");
    let invite_raw = raw_request(
        "INVITE",
        "sip:alice@localhost",
        "<sip:carol@localhost>;tag=carol",
        "<sip:alice@localhost>",
        "call-hijack-check",
        1,
        Some(&contact),
        &[],
        "",
    );
    let invite = parse_outbound(&handler.handle(&invite_raw, caller));
    assert!(invite
        .iter()
        .any(|(addr, msg)| *addr == original_peer && msg.method() == Some(&Method::Invite)));
}

#[test]
fn scenario_20_invite_extension_with_display_name_succeeds() {
    let (handler, _events) = setup();
    let peer = loopback(5200);
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: \"Alice Smith\" <sip:alice@localhost>;tag=display-1\r\n\
         To: \"Alice Smith\" <sip:alice@localhost>\r\n\
         Call-ID: reg-display\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:alice@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let reg = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    assert_eq!(
        reg.first().expect("REGISTER response").1.status_code(),
        Some(200)
    );

    let caller = loopback(5100);
    let out =
        parse_outbound(&handler.handle(&make_invite(caller, "alice", "call-display", ""), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == peer && msg.method() == Some(&Method::Invite)));
}
