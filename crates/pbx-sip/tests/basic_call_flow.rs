use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{parameter, Outbound, SipHandler, SipMessage, TransactionLayer};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup() -> (SipHandler, TransactionLayer) {
    let (registry, _events) = Registry::new();
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    );
    (handler, TransactionLayer::new())
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .map(|o| (o.addr, parse_message(&o.bytes).expect("outbound SIP")))
        .collect()
}

fn register_user(
    handler: &SipHandler,
    user: &str,
    peer: SocketAddr,
) -> Vec<(SocketAddr, SipMessage)> {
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
    parse_outbound(&handler.handle(raw.as_bytes(), peer))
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

fn response_from_request(
    code: u16,
    reason: &str,
    request: &SipMessage,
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

fn start_invite(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> SipMessage {
    register_user(handler, "bob", callee);
    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", call_id), caller));
    out.into_iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg)
        .expect("INVITE forwarded to callee")
}

fn established_call(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> (SipMessage, SipMessage) {
    let forwarded = start_invite(handler, caller, callee, call_id);
    let ok = response_from_request(200, "OK", &forwarded, "callee-200", &[], "");
    let out = parse_outbound(&handler.handle(&ok, callee));
    let forwarded_ok = out
        .into_iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg)
        .expect("200 OK forwarded to caller");
    (forwarded, forwarded_ok)
}

#[test]
fn provisional_183_is_forwarded_to_caller() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let forwarded = start_invite(&handler, caller, callee, "call-183");

    let progress = response_from_request(
        183,
        "Session Progress",
        &forwarded,
        "callee-183",
        &[("Require", "100rel"), ("RSeq", "1")],
        "",
    );
    let out = parse_outbound(&handler.handle(&progress, callee));
    let (addr, resp) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(183))
        .map(|(addr, msg)| (*addr, msg))
        .expect("183 forwarded to caller");
    assert_eq!(addr, caller);
    assert_eq!(resp.header("Require"), Some("100rel"));
    assert_eq!(resp.header("RSeq"), Some("1"));
}

#[test]
fn bye_from_callee_returns_200_and_forwards_to_caller() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (forwarded_invite, _ok) = established_call(&handler, caller, callee, "call-bye-callee");
    let callee_local_tag = parameter(forwarded_invite.header("From").expect("From"), "tag")
        .expect("our callee-facing tag");

    let bye = format!(
        "BYE sip:alice@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {callee};branch={}\r\n\
         From: <sip:bob@localhost>;tag=callee-200\r\n\
         To: <sip:alice@localhost>;tag={callee_local_tag}\r\n\
         Call-ID: call-bye-callee\r\n\
         CSeq: 2 BYE\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes();
    let out = parse_outbound(&handler.handle(&bye, callee));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.status_code() == Some(200)));
    let (addr, fwd) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.method() == Some(&Method::Bye))
        .map(|(addr, msg)| (*addr, msg))
        .expect("BYE forwarded to caller");
    assert_eq!(addr, caller);
    assert!(fwd.header("To").unwrap_or("").contains("caller-tag"));
    assert!(fwd.header("From").unwrap_or("").contains(";tag="));
}

#[test]
fn cancel_returns_200_and_487_with_invite_cseq_and_forwards_cancel() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let _forwarded = start_invite(&handler, caller, callee, "call-cancel-fwd");

    let cancel = format!(
        "CANCEL sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: call-cancel-fwd\r\n\
         CSeq: 1 CANCEL\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes();
    let out = parse_outbound(&handler.handle(&cancel, caller));
    let responses: Vec<String> = out
        .iter()
        .filter(|(addr, msg)| *addr == caller && !msg.is_request())
        .map(|(_, msg)| {
            format!(
                "{} {}",
                msg.status_code().unwrap_or(0),
                msg.header("CSeq").unwrap_or("")
            )
        })
        .collect();
    assert!(responses.iter().any(|r| r == "200 1 CANCEL"));
    assert!(responses.iter().any(|r| r == "487 1 INVITE"));
    assert!(out.iter().any(|(addr, msg)| *addr == callee
        && msg.method() == Some(&Method::Cancel)
        && msg.header("CSeq") == Some("1 CANCEL")));
}

#[test]
fn invite_486_forwards_to_caller_and_transaction_acks_callee() {
    let (handler, mut layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let t0 = Instant::now();
    register_user(&handler, "bob", callee);

    let invite = invite_raw(caller, "bob", "call-486");
    let received = layer.receive(&invite, caller, t0);
    let deliver = received.deliver.expect("INVITE delivered");
    let out = handler.handle(&deliver, caller);
    let sent = parse_outbound(&layer.send(out, t0));
    let forwarded = sent
        .iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .expect("INVITE forwarded");
    let fwd_branch = parameter(forwarded.header("Via").expect("Via"), "branch").expect("branch");

    let busy = response_from_request(486, "Busy Here", &forwarded, "callee-busy", &[], "");
    let busy_received = layer.receive(&busy, callee, t0 + Duration::from_millis(100));
    assert!(busy_received.deliver.is_some());
    let ack = busy_received
        .outbound
        .iter()
        .map(|o| parse_message(&o.bytes).expect("ACK"))
        .find(|msg| msg.method() == Some(&Method::Ack))
        .expect("client transaction should ACK non-2xx final");
    assert_eq!(ack.header("CSeq"), Some("1 ACK"));
    assert_eq!(
        parameter(ack.header("Via").expect("Via"), "branch").as_deref(),
        Some(fwd_branch.as_str())
    );
    assert!(ack.header("To").unwrap_or("").contains("callee-busy"));

    let delivered = busy_received.deliver.expect("486 delivered to handler");
    let out = handler.handle(&delivered, callee);
    let final_sent = parse_outbound(&layer.send(out, t0 + Duration::from_millis(200)));
    assert!(final_sent
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(486)));
}

#[test]
fn compact_headers_register_end_to_end() {
    let (handler, _layer) = setup();
    let peer = loopback(5200);
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         v: SIP/2.0/UDP {peer};branch={}\r\n\
         f: \"Alice\" <sip:alice@localhost>;tag=compact\r\n\
         t: <sip:alice@localhost>\r\n\
         i: compact-reg\r\n\
         CSeq: 1 REGISTER\r\n\
         m: <sip:alice@{peer}>\r\n\
         l: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    let (_, resp) = out.first().expect("compact REGISTER response");
    assert_eq!(resp.status_code(), Some(200));
    assert_eq!(resp.header("Call-ID"), Some("compact-reg"));
}

#[allow(clippy::too_many_arguments)]
fn in_dialog_request(
    method: &str,
    caller: SocketAddr,
    target: &str,
    from_tag: &str,
    to_tag: Option<&str>,
    call_id: &str,
    cseq: u32,
    extra: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let to = match to_tag {
        Some(tag) => format!("<sip:{target}@localhost>;tag={tag}"),
        None => format!("<sip:{target}@localhost>"),
    };
    let mut s = format!(
        "{method} sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag={from_tag}\r\n\
         To: {to}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} {method}\r\n\
         Max-Forwards: 70\r\n",
        new_branch()
    );
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
    s.push_str(body);
    s.into_bytes()
}

#[test]
fn info_is_forwarded_to_callee_with_rewritten_tags() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (forwarded_invite, forwarded_ok) =
        established_call(&handler, caller, callee, "call-info-fwd");
    let callee_local_tag =
        parameter(forwarded_invite.header("From").expect("From"), "tag").expect("callee tag");
    let caller_tag = parameter(forwarded_ok.header("To").expect("To"), "tag").expect("caller tag");
    let body = "Signal=7\r\nDuration=80\r\n";
    let info = in_dialog_request(
        "INFO",
        caller,
        "bob",
        "caller-tag",
        Some(&caller_tag),
        "call-info-fwd",
        2,
        &[("Content-Type", "application/dtmf-relay")],
        body,
    );
    let out = parse_outbound(&handler.handle(&info, caller));
    let fwd = out
        .iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Info))
        .map(|(_, msg)| msg)
        .expect("INFO forwarded to callee");
    assert_eq!(
        parameter(fwd.header("From").expect("From"), "tag").as_deref(),
        Some(callee_local_tag.as_str())
    );
    assert!(fwd.header("To").unwrap_or("").contains("tag=callee-200"));
}

#[test]
fn info_with_unsupported_content_type_returns_415() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (_, forwarded_ok) = established_call(&handler, caller, callee, "call-info-415");
    let caller_tag = parameter(forwarded_ok.header("To").expect("To"), "tag").expect("caller tag");
    let info = in_dialog_request(
        "INFO",
        caller,
        "bob",
        "caller-tag",
        Some(&caller_tag),
        "call-info-415",
        2,
        &[("Content-Type", "application/json")],
        "{}",
    );
    let out = parse_outbound(&handler.handle(&info, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(415)));
}

#[test]
fn prack_without_rseq_returns_400() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let forwarded = start_invite(&handler, caller, callee, "call-prack-400");
    let progress = response_from_request(
        183,
        "Session Progress",
        &forwarded,
        "callee-early",
        &[("Require", "100rel"), ("RSeq", "1")],
        "",
    );
    let out = parse_outbound(&handler.handle(&progress, callee));
    let progress_resp = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(183))
        .map(|(_, msg)| msg.clone())
        .expect("183 forwarded");
    let caller_tag = parameter(progress_resp.header("To").expect("To"), "tag").expect("tag");
    let prack = in_dialog_request(
        "PRACK",
        caller,
        "bob",
        "caller-tag",
        Some(&caller_tag),
        "call-prack-400",
        2,
        &[("RAck", "1 1 INVITE")],
        "",
    );
    let out = parse_outbound(&handler.handle(&prack, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(400)));
}

#[test]
fn update_with_invalid_sdp_returns_488() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (_, forwarded_ok) = established_call(&handler, caller, callee, "call-update-488");
    let caller_tag = parameter(forwarded_ok.header("To").expect("To"), "tag").expect("tag");
    let update = in_dialog_request(
        "UPDATE",
        caller,
        "bob",
        "caller-tag",
        Some(&caller_tag),
        "call-update-488",
        2,
        &[("Content-Type", "application/sdp")],
        "v=0\r\n",
    );
    let out = parse_outbound(&handler.handle(&update, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(488)));
}

#[test]
fn reinvite_without_sdp_returns_488() {
    let (handler, _layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (_, forwarded_ok) = established_call(&handler, caller, callee, "call-reinvite-488");
    let caller_tag = parameter(forwarded_ok.header("To").expect("To"), "tag").expect("tag");
    let reinvite = in_dialog_request(
        "INVITE",
        caller,
        "bob",
        "caller-tag",
        Some(&caller_tag),
        "call-reinvite-488",
        2,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&reinvite, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(488)));
}
