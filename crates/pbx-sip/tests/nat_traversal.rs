use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message};
use pbx_sip::SipHandler;

fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
}

fn setup() -> SipHandler {
    let (registry, _events) = Registry::new();
    SipHandler::new(
        registry,
        addr([127, 0, 0, 1], 5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
}

fn options_request(via: &str, call_id: &str) -> Vec<u8> {
    format!(
        "OPTIONS sip:localhost SIP/2.0\r\n\
         Via: {via}\r\n\
         From: <sip:probe@localhost>;tag=probe\r\n\
         To: <sip:localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

#[test]
fn response_adds_received_and_rport_for_natted_via() {
    let handler = setup();
    let peer = addr([198, 51, 100, 44], 40000);
    let branch = new_branch();
    let request = options_request(
        &format!("SIP/2.0/UDP 10.0.0.5:6000;branch={branch};rport"),
        "nat-1",
    );
    let out = handler.handle(&request, peer);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].addr, peer);
    let response = parse_message(&out[0].bytes).expect("response");
    let via = response.header("Via").unwrap_or("");
    assert!(via.contains(&format!("branch={branch}")), "via: {via}");
    assert!(via.contains("received=198.51.100.44"), "via: {via}");
    assert!(via.contains("rport=40000"), "via: {via}");
}

#[test]
fn response_adds_received_for_different_source_without_rport() {
    let handler = setup();
    let peer = addr([198, 51, 100, 45], 40001);
    let branch = new_branch();
    let request = options_request(
        &format!("SIP/2.0/UDP 10.0.0.5:6000;branch={branch}"),
        "nat-2",
    );
    let out = handler.handle(&request, peer);
    let response = parse_message(&out[0].bytes).expect("response");
    let via = response.header("Via").unwrap_or("");
    assert!(via.contains("received=198.51.100.45"), "via: {via}");
    assert!(!via.contains("rport="), "via: {via}");
}

#[test]
fn response_via_is_unchanged_for_local_source_without_rport() {
    let handler = setup();
    let peer = addr([127, 0, 0, 1], 5200);
    let branch = new_branch();
    let original = format!("SIP/2.0/UDP 127.0.0.1:5100;branch={branch}");
    let request = options_request(&original, "nat-3");
    let out = handler.handle(&request, peer);
    let response = parse_message(&out[0].bytes).expect("response");
    assert_eq!(response.header("Via"), Some(original.as_str()));
    assert!(!response.header("Via").unwrap_or("").contains("received="));
}
