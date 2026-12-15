use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{parameter, Outbound, SipHandler, SipMessage};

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

fn register_contact(handler: &SipHandler, user: &str, peer: SocketAddr) {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{peer}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}-{peer}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    assert_eq!(out[0].1.status_code(), Some(200));
}

fn invite_request(
    caller: SocketAddr,
    target: &str,
    call_id: &str,
    extra: &[(&str, &str)],
) -> Vec<u8> {
    let mut s = format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Max-Forwards: 70\r\n",
        new_branch()
    );
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str("Content-Length: 0\r\n\r\n");
    s.into_bytes()
}

fn response_from_request(
    code: u16,
    reason: &str,
    request: &SipMessage,
    to_tag: &str,
    extra: &[(&str, &str)],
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
    for rr in request.header_all("Record-Route") {
        s.push_str(&format!("Record-Route: {rr}\r\n"));
    }
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str("Content-Length: 0\r\n\r\n");
    s.into_bytes()
}

fn established_call(
    handler: &SipHandler,
    caller: SocketAddr,
    callee: SocketAddr,
    call_id: &str,
) -> (SipMessage, SipMessage) {
    register_contact(handler, "bob", callee);
    let out = parse_outbound(&handler.handle(&invite_request(caller, "bob", call_id, &[]), caller));
    let forwarded = out
        .into_iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg)
        .expect("forwarded INVITE");
    let ok = response_from_request(200, "OK", &forwarded, "callee-200", &[]);
    let out = parse_outbound(&handler.handle(&ok, callee));
    let caller_ok = out
        .into_iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg)
        .expect("forwarded 200");
    (forwarded, caller_ok)
}

#[test]
fn invite_forks_parallel_to_all_registered_contacts() {
    let handler = setup();
    let caller = loopback(5100);
    let peer_a = loopback(5200);
    let peer_b = loopback(5300);
    register_contact(&handler, "bob", peer_a);
    register_contact(&handler, "bob", peer_b);

    let out =
        parse_outbound(&handler.handle(&invite_request(caller, "bob", "fork-1", &[]), caller));
    let forks: Vec<&(SocketAddr, SipMessage)> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .collect();
    assert_eq!(forks.len(), 2);
    let mut destinations: Vec<SocketAddr> = forks.iter().map(|(addr, _)| *addr).collect();
    destinations.sort();
    assert_eq!(destinations, vec![peer_a, peer_b]);

    let mut from_tags = std::collections::HashSet::new();
    let mut branches = std::collections::HashSet::new();
    for (_, fwd) in &forks {
        from_tags.insert(parameter(fwd.header("From").expect("From"), "tag").expect("tag"));
        branches.insert(parameter(fwd.header("Via").expect("Via"), "branch").expect("branch"));
        assert_eq!(fwd.header("Max-Forwards"), Some("69"));
        assert!(fwd
            .header_all("Record-Route")
            .iter()
            .any(|rr| rr.contains("127.0.0.1:5060")));
    }
    assert_eq!(from_tags.len(), 2);
    assert_eq!(branches.len(), 2);
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(100)));
}

#[test]
fn fork_200_cancels_other_branch_and_routes_ack_to_winner() {
    let handler = setup();
    let caller = loopback(5100);
    let peer_a = loopback(5200);
    let peer_b = loopback(5300);
    register_contact(&handler, "bob", peer_a);
    register_contact(&handler, "bob", peer_b);

    let out =
        parse_outbound(&handler.handle(&invite_request(caller, "bob", "fork-2", &[]), caller));
    let fwd_to = |addr: SocketAddr| {
        out.iter()
            .find(|(a, msg)| *a == addr && msg.method() == Some(&Method::Invite))
            .map(|(_, msg)| msg.clone())
            .expect("forked INVITE")
    };
    let fwd_a = fwd_to(peer_a);
    let fwd_b = fwd_to(peer_b);

    let ringing_a = response_from_request(180, "Ringing", &fwd_a, "callee-a", &[]);
    let out = parse_outbound(&handler.handle(&ringing_a, peer_a));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(180)));

    let ok_b = response_from_request(200, "OK", &fwd_b, "callee-b", &[]);
    let out = parse_outbound(&handler.handle(&ok_b, peer_b));
    let caller_ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 forwarded to caller");
    let cancel_to_a = out
        .iter()
        .find(|(addr, msg)| *addr == peer_a && msg.method() == Some(&Method::Cancel))
        .map(|(_, msg)| msg.clone())
        .expect("other branch cancelled");
    assert_eq!(cancel_to_a.header("CSeq"), Some("1 CANCEL"));
    assert_eq!(cancel_to_a.header("Call-ID"), Some("fork-2"));

    let caller_tag = parameter(caller_ok.header("To").expect("To"), "tag").expect("tag");
    let ack = format!(
        "ACK sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>;tag={caller_tag}\r\n\
         Call-ID: fork-2\r\n\
         CSeq: 1 ACK\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(ack.as_bytes(), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == peer_b && msg.method() == Some(&Method::Ack)));
}

#[test]
fn record_route_preserved_on_forwarded_request_and_response() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_contact(&handler, "bob", callee);

    let invite = invite_request(
        caller,
        "bob",
        "rr-1",
        &[("Record-Route", "<sip:caller-proxy@192.0.2.1;lr>")],
    );
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forwarded = out
        .iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .expect("forwarded INVITE");
    let forwarded_routes = forwarded.header_all("Record-Route");
    assert!(forwarded_routes.iter().any(|rr| rr.contains("192.0.2.1")));
    assert!(forwarded_routes
        .iter()
        .any(|rr| rr.contains("127.0.0.1:5060")));

    let ok = response_from_request(200, "OK", &forwarded, "callee-rr", &[]);
    let out = parse_outbound(&handler.handle(&ok, callee));
    let response_routes: Vec<String> = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| {
            msg.header_all("Record-Route")
                .into_iter()
                .map(str::to_string)
                .collect()
        })
        .expect("200 forwarded");
    assert!(response_routes.iter().any(|rr| rr.contains("192.0.2.1")));
    assert!(response_routes
        .iter()
        .any(|rr| rr.contains("127.0.0.1:5060")));
}

#[test]
fn in_dialog_route_pops_own_hop_and_decrements_max_forwards() {
    let handler = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let (_, caller_ok) = established_call(&handler, caller, callee, "route-1");
    let caller_tag = parameter(caller_ok.header("To").expect("To"), "tag").expect("tag");

    let ack = format!(
        "ACK sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>;tag={caller_tag}\r\n\
         Call-ID: route-1\r\n\
         CSeq: 1 ACK\r\n\
         Max-Forwards: 5\r\n\
         Route: <sip:127.0.0.1:5060;lr>, <sip:next@10.0.0.9;lr>\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(ack.as_bytes(), caller));
    let fwd = out
        .iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Ack))
        .map(|(_, msg)| msg)
        .expect("ACK forwarded to callee");
    let route = fwd.header("Route").unwrap_or("");
    assert!(route.contains("10.0.0.9"));
    assert!(!route.contains("127.0.0.1:5060"));
    assert_eq!(fwd.header("Max-Forwards"), Some("4"));
    assert!(fwd.header("Via").unwrap_or("").contains("127.0.0.1:5100"));
}

#[test]
fn loop_and_max_forwards_rejections() {
    let handler = setup();
    let peer = loopback(5100);

    let looped = format!(
        "OPTIONS sip:localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP 127.0.0.1:5060;branch={}\r\n\
         From: <sip:alice@localhost>;tag=loop\r\n\
         To: <sip:localhost>\r\n\
         Call-ID: loop-1\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(looped.as_bytes(), peer));
    assert_eq!(out[0].1.status_code(), Some(482));

    let too_many = format!(
        "OPTIONS sip:localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={}\r\n\
         From: <sip:alice@localhost>;tag=hops\r\n\
         To: <sip:localhost>\r\n\
         Call-ID: hops-1\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 0\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    let out = parse_outbound(&handler.handle(too_many.as_bytes(), peer));
    assert_eq!(out[0].1.status_code(), Some(483));
}
