use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler, SipMessage, TransactionLayer};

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

fn register_request(user: &str, peer: SocketAddr, branch: &str) -> Vec<u8> {
    format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .map(|o| (o.addr, parse_message(&o.bytes).expect("outbound SIP")))
        .collect()
}

#[test]
fn duplicate_register_is_absorbed_and_cached_200_is_resent() {
    let (handler, mut layer) = setup();
    let peer = loopback(5100);
    let t0 = Instant::now();
    let branch = new_branch();
    let raw = register_request("alice", peer, &branch);

    let received = layer.receive(&raw, peer, t0);
    let deliver = received.deliver.expect("first REGISTER delivered");
    let handler_out = handler.handle(&deliver, peer);
    let sent = layer.send(handler_out, t0);
    let sent_msgs = parse_outbound(&sent);
    assert_eq!(sent_msgs.len(), 1);
    assert_eq!(sent_msgs[0].0, peer);
    assert_eq!(sent_msgs[0].1.status_code(), Some(200));

    let duplicate = layer.receive(&raw, peer, t0 + Duration::from_secs(1));
    assert!(duplicate.deliver.is_none());
    let resent = parse_outbound(&duplicate.outbound);
    assert_eq!(resent.len(), 1);
    assert_eq!(resent[0].0, peer);
    assert_eq!(resent[0].1.status_code(), Some(200));
    assert_eq!(resent[0].1.header("Call-ID"), Some("reg-alice"));
}

#[test]
fn forwarded_invite_retransmits_on_timer_a_and_stops_after_180() {
    let (handler, mut layer) = setup();
    let caller = loopback(5100);
    let callee = loopback(5200);
    let t0 = Instant::now();

    let reg = register_request("bob", callee, &new_branch());
    let reg_out = handler.handle(&reg, callee);
    assert_eq!(parse_outbound(&reg_out)[0].1.status_code(), Some(200));

    let call_id = "call-tx-1";
    let invite = format!(
        "INVITE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes();
    let received = layer.receive(&invite, caller, t0);
    let deliver = received.deliver.expect("INVITE delivered");
    let handler_out = handler.handle(&deliver, caller);
    let sent = layer.send(handler_out, t0);
    let forwarded = parse_outbound(&sent)
        .into_iter()
        .find(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg)
        .expect("INVITE forwarded to callee");

    let retransmit = layer.tick(t0 + Duration::from_millis(500));
    assert!(parse_outbound(&retransmit.outbound)
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)));

    let mut ringing = SipMessage::new_response(180, "Ringing");
    for name in ["Via", "From", "Call-ID", "CSeq"] {
        if let Some(value) = forwarded.header(name) {
            ringing.add_header(name, value);
        }
    }
    ringing.set_header(
        "To",
        &format!("{};tag=callee-tag", forwarded.header("To").unwrap_or("")),
    );
    let ring_bytes = ringing.into_bytes();
    let received = layer.receive(&ring_bytes, callee, t0 + Duration::from_millis(600));
    assert!(received.deliver.is_some());

    let after_provisional = layer.tick(t0 + Duration::from_secs(2));
    assert!(!parse_outbound(&after_provisional.outbound)
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)));
}
