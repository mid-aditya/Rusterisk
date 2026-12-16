use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use pbx_core::accounts::{Endpoint, EndpointStore, Identify};
use pbx_core::registry::Registry;
use pbx_core::{Trunk, TrunkDirection};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler, SipMessage};

fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
}

fn setup(store: EndpointStore) -> SipHandler {
    let (registry, _events) = Registry::new();
    SipHandler::new(
        registry,
        addr([127, 0, 0, 1], 5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(store)
}

fn store_with_trunk(trunk: Trunk) -> EndpointStore {
    let store = EndpointStore::new();
    store.add_endpoint(Endpoint::new("ep-trunk")).unwrap();
    if trunk.direction == TrunkDirection::Inbound {
        store
            .add_identify(Identify::new("id-carrier", "ep-trunk").with_ip("10.0.0.0/24"))
            .unwrap();
    }
    store.add_trunk(trunk).unwrap();
    store
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .map(|item| {
            (
                item.addr,
                parse_message(&item.bytes).expect("outbound SIP datagram must parse"),
            )
        })
        .collect()
}

fn invites(out: &[(SocketAddr, SipMessage)]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .cloned()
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

#[allow(clippy::too_many_arguments)]
fn make_invite(
    caller: SocketAddr,
    from: &str,
    target_uri: &str,
    target_to: &str,
    call_id: &str,
    cseq: u32,
    extra: &[(&str, &str)],
    body: &str,
) -> Vec<u8> {
    let contact = format!("<sip:caller@{caller}>");
    raw_request(
        "INVITE",
        target_uri,
        from,
        target_to,
        call_id,
        cseq,
        Some(&contact),
        extra,
        body,
    )
}

fn register_bob(handler: &SipHandler, bob: SocketAddr) {
    let contact = format!("<sip:bob@{bob}>");
    let raw = raw_request(
        "REGISTER",
        "sip:127.0.0.1:5060",
        "<sip:bob@localhost>;tag=reg-bob",
        "<sip:bob@localhost>",
        "reg-bob",
        1,
        Some(&contact),
        &[("Expires", "300")],
        "",
    );
    let out = parse_outbound(&handler.handle(&raw, bob));
    assert_eq!(
        out.first().expect("bob registration").1.status_code(),
        Some(200)
    );
}

fn response_from_request(code: u16, reason: &str, request: &SipMessage, to_tag: &str) -> Vec<u8> {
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
        "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

fn extract_tag(header: &str) -> String {
    header
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tag="))
        .unwrap_or("")
        .to_string()
}

fn outbound_invite(caller: SocketAddr, call_id: &str) -> Vec<u8> {
    make_invite(
        caller,
        "<sip:alice@localhost>;tag=caller-tag",
        "sip:18005550100@localhost",
        "<sip:18005550100@localhost>",
        call_id,
        1,
        &[("P-Asserted-Identity", "<sip:1001@pbx.local>")],
        "",
    )
}

#[test]
fn inbound_trunk_call_preserves_caller_id_and_reaches_local_extension() {
    let trunk = Trunk::new("carrier", "ep-trunk")
        .with_direction(TrunkDirection::Inbound)
        .with_max_concurrent(1);
    let handler = setup(store_with_trunk(trunk));
    let bob = addr([127, 0, 0, 1], 5300);
    let trunk_peer = addr([10, 0, 0, 5], 5060);
    register_bob(&handler, bob);

    let inbound = make_invite(
        trunk_peer,
        "\"Carrier CLI\" <sip:+15551234@carrier.example>;tag=carrier-tag",
        "sip:bob@localhost",
        "<sip:bob@localhost>",
        "call-inbound",
        1,
        &[("P-Asserted-Identity", "<sip:+15551234@carrier.example>")],
        "",
    );
    let out = parse_outbound(&handler.handle(&inbound, trunk_peer));
    let forwarded = invites(&out);
    assert_eq!(forwarded.len(), 1);
    assert_eq!(forwarded[0].0, bob);
    let from = forwarded[0].1.header("From").unwrap_or("");
    assert!(from.contains("Carrier CLI"), "from header: {from}");
    assert!(
        from.contains("+15551234@carrier.example"),
        "from header: {from}"
    );
    assert_eq!(
        forwarded[0].1.header("P-Asserted-Identity"),
        Some("<sip:+15551234@carrier.example>")
    );

    let second_inbound = make_invite(
        trunk_peer,
        "\"Carrier CLI\" <sip:+15551234@carrier.example>;tag=carrier-tag",
        "sip:bob@localhost",
        "<sip:bob@localhost>",
        "call-inbound-2",
        1,
        &[("P-Asserted-Identity", "<sip:+15551234@carrier.example>")],
        "",
    );
    let out = parse_outbound(&handler.handle(&second_inbound, trunk_peer));
    assert_eq!(
        out.first()
            .expect("inbound concurrency reject")
            .1
            .status_code(),
        Some(503)
    );
    assert!(invites(&out).is_empty());
}

#[test]
fn outbound_trunk_rewrites_uri_and_caller_id_and_fails_over() {
    let primary = addr([203, 0, 113, 10], 5060);
    let secondary = addr([203, 0, 113, 11], 5062);
    let trunk = Trunk::new("carrier", "ep-trunk")
        .with_target(primary)
        .with_target(secondary)
        .with_prefix("1")
        .with_caller_id("<sip:+15550000000@pbx.example>");
    let handler = setup(store_with_trunk(trunk));
    let caller = addr([192, 0, 2, 10], 5060);

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-trunk-1"), caller));
    let first_invites = invites(&out);
    assert_eq!(first_invites.len(), 1);
    assert_eq!(first_invites[0].0, primary);
    let first = &first_invites[0].1;
    assert_eq!(first.request_uri(), Some("sip:18005550100@203.0.113.10"));
    let first_from = first.header("From").unwrap_or("");
    assert!(first_from.starts_with("<sip:+15550000000@pbx.example>;tag="));
    assert_eq!(
        first.header_all("P-Asserted-Identity"),
        vec!["<sip:+15550000000@pbx.example>"]
    );

    let failed = response_from_request(503, "Service Unavailable", first, "primary-tag");
    let out = parse_outbound(&handler.handle(&failed, primary));
    let second_invites = invites(&out);
    assert_eq!(second_invites.len(), 1);
    assert_eq!(second_invites[0].0, secondary);
    let second = &second_invites[0].1;
    assert_eq!(
        second.request_uri(),
        Some("sip:18005550100@203.0.113.11:5062")
    );
    let second_from = second.header("From").unwrap_or("");
    assert!(second_from.starts_with("<sip:+15550000000@pbx.example>;tag="));
    assert_ne!(extract_tag(first_from), extract_tag(second_from));

    let ok = response_from_request(200, "OK", second, "secondary-tag");
    let out = parse_outbound(&handler.handle(&ok, secondary));
    assert!(out
        .iter()
        .any(|(target, msg)| *target == caller && msg.status_code() == Some(200)));
}

#[test]
fn outbound_trunk_uses_endpoint_caller_id_fallback() {
    let primary = addr([203, 0, 113, 20], 5060);
    let store = EndpointStore::new();
    store
        .add_endpoint(Endpoint::new("ep-trunk").with_caller_id("1001"))
        .unwrap();
    store
        .add_trunk(
            Trunk::new("carrier", "ep-trunk")
                .with_target(primary)
                .with_prefix("2"),
        )
        .unwrap();
    let handler = setup(store);
    let caller = addr([192, 0, 2, 20], 5060);

    let invite = make_invite(
        caller,
        "<sip:alice@localhost>;tag=caller-tag",
        "sip:2001@localhost",
        "<sip:2001@localhost>",
        "call-fallback",
        1,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forwarded = invites(&out);
    assert_eq!(forwarded.len(), 1);
    let from = forwarded[0].1.header("From").unwrap_or("");
    assert!(
        from.starts_with("<sip:1001@127.0.0.1>;tag="),
        "from: {from}"
    );
    assert_eq!(
        forwarded[0].1.header("P-Asserted-Identity"),
        Some("<sip:1001@127.0.0.1>")
    );
}

#[test]
fn trunk_failover_exhausted_returns_error_and_releases_concurrency() {
    let primary = addr([203, 0, 113, 30], 5060);
    let secondary = addr([203, 0, 113, 31], 5060);
    let trunk = Trunk::new("carrier", "ep-trunk")
        .with_target(primary)
        .with_target(secondary)
        .with_prefix("1")
        .with_max_concurrent(1);
    let handler = setup(store_with_trunk(trunk));
    let caller = addr([192, 0, 2, 30], 5060);

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-exhaust-1"), caller));
    let first = invites(&out).into_iter().next().expect("first INVITE").1;
    let failed = response_from_request(503, "Service Unavailable", &first, "p1");
    let out = parse_outbound(&handler.handle(&failed, primary));
    let second = invites(&out).into_iter().next().expect("failover INVITE").1;
    let failed2 = response_from_request(503, "Service Unavailable", &second, "p2");
    let out = parse_outbound(&handler.handle(&failed2, secondary));
    assert!(out
        .iter()
        .any(|(target, msg)| *target == caller && msg.status_code() == Some(503)));
    assert!(invites(&out).is_empty());

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-exhaust-2"), caller));
    let next = invites(&out);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].0, primary);
}

#[test]
fn trunk_concurrency_limit_blocks_and_cancel_releases() {
    let primary = addr([203, 0, 113, 40], 5060);
    let trunk = Trunk::new("carrier", "ep-trunk")
        .with_target(primary)
        .with_prefix("1")
        .with_max_concurrent(1);
    let handler = setup(store_with_trunk(trunk));
    let caller = addr([192, 0, 2, 40], 5060);

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-conc-1"), caller));
    assert_eq!(invites(&out).len(), 1);
    let trying = out
        .iter()
        .find(|(target, msg)| *target == caller && msg.status_code() == Some(100))
        .map(|(_, msg)| msg.clone())
        .expect("100 Trying to caller");
    let caller_to_tag = extract_tag(trying.header("To").unwrap_or(""));

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-conc-2"), caller));
    assert_eq!(
        out.first().expect("concurrency reject").1.status_code(),
        Some(503)
    );
    assert!(invites(&out).is_empty());

    let cancel = raw_request(
        "CANCEL",
        "sip:18005550100@localhost",
        "<sip:alice@localhost>;tag=caller-tag",
        &format!("<sip:18005550100@localhost>;tag={caller_to_tag}"),
        "call-conc-1",
        1,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&cancel, caller));
    assert!(out
        .iter()
        .any(|(target, msg)| *target == caller && msg.status_code() == Some(200)));
    assert!(out
        .iter()
        .any(|(target, msg)| *target == caller && msg.status_code() == Some(487)));
    assert!(out
        .iter()
        .any(|(target, msg)| *target == primary && msg.method() == Some(&Method::Cancel)));

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-conc-3"), caller));
    let next = invites(&out);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].0, primary);
}

#[test]
fn trunk_cps_limit_rejects_with_retry_after() {
    let primary = addr([203, 0, 113, 50], 5060);
    let trunk = Trunk::new("carrier", "ep-trunk")
        .with_target(primary)
        .with_prefix("1")
        .with_max_cps(1);
    let handler = setup(store_with_trunk(trunk));
    let caller = addr([192, 0, 2, 50], 5060);

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-cps-1"), caller));
    assert_eq!(invites(&out).len(), 1);

    let out = parse_outbound(&handler.handle(&outbound_invite(caller, "call-cps-2"), caller));
    let (target, resp) = out.first().expect("cps reject");
    assert_eq!(*target, caller);
    assert_eq!(resp.status_code(), Some(503));
    assert_eq!(resp.header("Retry-After"), Some("1"));
    assert!(invites(&out).is_empty());
}
