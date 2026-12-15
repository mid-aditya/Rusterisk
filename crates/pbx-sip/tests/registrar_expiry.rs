use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::thread;
use std::time::Duration;

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler, SipMessage};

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

fn send_register(
    handler: &SipHandler,
    peer: SocketAddr,
    contacts: &str,
    expires: Option<u32>,
) -> SipMessage {
    let expires_line = expires
        .map(|value| format!("Expires: {value}\r\n"))
        .unwrap_or_default();
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={}\r\n\
         From: <sip:bob@localhost>;tag=reg\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: reg-{peer}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: {contacts}\r\n\
         {expires_line}Content-Length: 0\r\n\r\n",
        new_branch(),
        contacts = contacts
    );
    let out = parse_outbound(&handler.handle(raw.as_bytes(), peer));
    out.into_iter()
        .find(|(addr, msg)| *addr == peer && msg.status_code() == Some(200))
        .map(|(_, msg)| msg)
        .expect("200 OK to REGISTER")
}

fn send_invite(
    handler: &SipHandler,
    caller: SocketAddr,
    call_id: &str,
) -> Vec<(SocketAddr, SipMessage)> {
    let raw = format!(
        "INVITE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    );
    parse_outbound(&handler.handle(raw.as_bytes(), caller))
}

#[test]
fn contact_expires_overrides_header_and_expired_contact_is_evicted() {
    let handler = setup();
    let caller = loopback(5100);
    let peer_a = loopback(5200);
    let peer_b = loopback(5300);
    let resp = send_register(
        &handler,
        peer_a,
        "<sip:bob@127.0.0.1:5200>;expires=1",
        Some(300),
    );
    let contacts = resp.header_all("Contact");
    assert_eq!(contacts.len(), 1);
    assert!(contacts[0].contains("expires=1"));
    assert_eq!(resp.header("Expires"), Some("300"));
    let resp_b = send_register(
        &handler,
        peer_b,
        "<sip:bob@127.0.0.1:5300>;expires=60",
        Some(300),
    );
    assert!(resp_b
        .header("Contact")
        .unwrap_or("")
        .contains("expires=60"));

    thread::sleep(Duration::from_millis(1200));

    let out = send_invite(&handler, caller, "expiry-1");
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![peer_b]);
    assert!(!forks.contains(&peer_a));
}

#[test]
fn expires_zero_contact_removes_only_that_contact_and_header_only_removes_all() {
    let handler = setup();
    let caller = loopback(5100);
    let peer_a = loopback(5200);
    let peer_b = loopback(5300);
    let reg_a = send_register(
        &handler,
        peer_a,
        "<sip:bob@127.0.0.1:5200>;expires=60",
        None,
    );
    assert!(reg_a.header("Contact").unwrap_or("").contains("5200"));
    let reg_b = send_register(
        &handler,
        peer_b,
        "<sip:bob@127.0.0.1:5300>;expires=120",
        None,
    );
    assert!(reg_b.header("Contact").unwrap_or("").contains("5300"));

    let unreg_a = send_register(&handler, peer_a, "<sip:bob@127.0.0.1:5200>", Some(0));
    assert_eq!(unreg_a.header("Expires"), Some("0"));

    let out = send_invite(&handler, caller, "expiry-2");
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![peer_b]);

    let unreg_all = send_register(&handler, peer_b, "", Some(0));
    assert_eq!(unreg_all.header("Expires"), Some("0"));
    let out = send_invite(&handler, caller, "expiry-3");
    assert!(out.iter().any(|(_, msg)| msg.status_code() == Some(404)));
}

#[test]
fn re_registering_same_contact_uri_refreshes_source_without_duplicating_fork() {
    let handler = setup();
    let caller = loopback(5100);
    let peer_a = loopback(5200);
    let peer_b = loopback(5300);
    send_register(
        &handler,
        peer_a,
        "<sip:bob@127.0.0.1:5200>;expires=60",
        None,
    );
    send_register(
        &handler,
        peer_b,
        "<sip:bob@127.0.0.1:5200>;expires=120",
        Some(120),
    );

    let out = send_invite(&handler, caller, "expiry-refresh");
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![peer_b]);
}
