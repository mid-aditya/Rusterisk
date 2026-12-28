use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{CallControlError, Outbound, SipHandler, SipMessage};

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

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .map(|o| (o.addr, parse_message(&o.bytes).expect("outbound SIP")))
        .collect()
}

fn register_user(handler: &SipHandler, user: &str, peer: SocketAddr) {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == peer && msg.status_code() == Some(200)));
}

fn invite_raw(caller: SocketAddr, target: &str, call_id: &str) -> Vec<u8> {
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes()
}

fn options_raw(caller: SocketAddr) -> Vec<u8> {
    format!(
        "OPTIONS sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=opt-1\r\n\
         To: <sip:127.0.0.1@localhost>\r\n\
         Call-ID: opt-drain\r\n\
         CSeq: 1 OPTIONS\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes()
}

fn answer_from_request(request: &SipMessage, to_tag: &str) -> Vec<u8> {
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
        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:bob@127.0.0.1:5200>\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

fn established_call(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> SipMessage {
    register_user(handler, "bob", callee);
    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", call_id), caller));
    let forwarded = out
        .into_iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg)
        .expect("INVITE forwarded to callee");
    let ok = answer_from_request(&forwarded, "callee-200");
    let out = parse_outbound(&handler.handle(&ok, callee));
    out.into_iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg)
        .expect("200 OK forwarded to caller")
}

#[test]
fn initial_invite_is_rejected_with_503_during_drain() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);
    handler.begin_drain();
    assert!(handler.is_draining());

    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-drain"), caller));
    let (addr, resp) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(503))
        .map(|(addr, msg)| (*addr, msg))
        .expect("503 returned to caller");
    assert_eq!(addr, caller);
    assert_eq!(resp.header("Retry-After"), Some("1"));
    assert!(
        !out.iter()
            .any(|(_, msg)| msg.method() == Some(&Method::Invite)),
        "INVITE must not be forwarded while draining"
    );
    assert_eq!(handler.active_calls(), 0);
}

#[test]
fn active_call_and_registrations_continue_during_drain() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let ok_to_caller = established_call(&handler, caller, callee, "call-active-drain");
    assert_eq!(handler.active_calls(), 1);

    handler.begin_drain();

    // A fresh call is rejected while the established call keeps working.
    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-new"), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(503)));

    // OPTIONS and REGISTER still work.
    let out = parse_outbound(&handler.handle(&options_raw(caller), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    register_user(&handler, "bob", callee);

    // The established dialog still forwards BYE.
    let to_header = ok_to_caller.header("To").expect("To header").to_string();
    let bye = format!(
        "BYE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: {to_header}\r\n\
         Call-ID: call-active-drain\r\n\
         CSeq: 2 BYE\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes();
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(
        out.iter()
            .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Bye)),
        "BYE forwarded to callee during drain"
    );
    assert_eq!(handler.active_calls(), 0, "drained call removed after BYE");
}

#[tokio::test]
async fn control_originate_is_rejected_while_draining() {
    let handler = setup();
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);
    handler.begin_drain();
    let error = handler
        .control_originate("alice", "bob")
        .await
        .expect_err("originate rejected during drain");
    assert!(matches!(error, CallControlError::Draining));
}

#[tokio::test]
async fn shared_drain_controller_switches_handler_and_wakes_waiters() {
    let handler = setup();
    let drain = handler.drain_controller();
    assert!(!handler.is_draining());
    let waiter = drain.clone();
    let task = tokio::spawn(async move { waiter.wait().await });
    assert!(drain.trigger());
    tokio::time::timeout(std::time::Duration::from_secs(2), task)
        .await
        .expect("drain waiter resolved")
        .expect("task joins");
    assert!(handler.is_draining());
    assert!(!drain.trigger(), "second trigger is a no-op");
}
