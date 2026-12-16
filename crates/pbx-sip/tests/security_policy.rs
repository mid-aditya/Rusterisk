use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use md5::Md5;
use pbx_core::accounts::{Aor, Auth, Endpoint, EndpointStore};
use pbx_core::registry::Registry;
use pbx_sip::digest::parse_challenge;
use pbx_sip::message::{new_branch, parse_message};
use pbx_sip::{AclRule, Outbound, SecurityEvent, SecurityPolicy, SipHandler, SipMessage};
use sha2::Digest as _;

fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
    SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
}

fn setup(accounts: EndpointStore, security: SecurityPolicy) -> SipHandler {
    let (registry, _events) = Registry::new();
    SipHandler::new(
        registry,
        addr([127, 0, 0, 1], 5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
    .with_security(security)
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
    s.push_str("Content-Length: 0\r\n\r\n");
    s.into_bytes()
}

fn options_request(peer: SocketAddr, call_id: &str) -> Vec<u8> {
    let contact = format!("<sip:probe@{peer}>");
    raw_request(
        "OPTIONS",
        "sip:localhost",
        "<sip:probe@localhost>;tag=probe",
        "<sip:localhost>",
        call_id,
        1,
        Some(&contact),
        &[],
    )
}

fn register_request(
    peer: SocketAddr,
    user: &str,
    call_id: &str,
    cseq: u32,
    authorization: Option<&str>,
) -> Vec<u8> {
    let from = format!("<sip:{user}@localhost>;tag=reg-{user}");
    let to = format!("<sip:{user}@localhost>");
    let contact = format!("<sip:{user}@{peer}>");
    let mut extra = vec![("Expires", "300")];
    if let Some(auth) = authorization {
        extra.push(("Authorization", auth));
    }
    raw_request(
        "REGISTER",
        "sip:127.0.0.1:5060",
        &from,
        &to,
        call_id,
        cseq,
        Some(&contact),
        &extra,
    )
}

fn accounts_with(user: &str, password: &str) -> EndpointStore {
    let store = EndpointStore::new();
    store
        .add_auth(Auth::new("auth-alice", user, password).with_realm("pbx.local"))
        .unwrap();
    store
        .add_endpoint(
            Endpoint::new("ep-alice")
                .with_aor("alice")
                .with_auth("auth-alice"),
        )
        .unwrap();
    store.add_aor(Aor::new("alice", "ep-alice")).unwrap();
    store
}

fn md5_hex(input: &str) -> String {
    let mut digest = Md5::new();
    digest.update(input.as_bytes());
    hex::encode(digest.finalize())
}

#[test]
fn acl_allowlist_denies_unlisted_and_deny_wins() {
    let security = SecurityPolicy::new()
        .allow("10.0.0.0/8")
        .unwrap()
        .deny("10.1.0.0/16")
        .unwrap();
    let handler = setup(EndpointStore::new(), security);

    let allowed = addr([10, 2, 3, 4], 5060);
    let denied = addr([10, 1, 2, 3], 5060);
    let unlisted = addr([192, 0, 2, 10], 5060);

    let out = parse_outbound(&handler.handle(&options_request(unlisted, "acl-1"), unlisted));
    assert_eq!(
        out.first().expect("acl response").1.status_code(),
        Some(403)
    );

    let out = parse_outbound(&handler.handle(&options_request(denied, "acl-2"), denied));
    assert_eq!(out.first().expect("deny wins").1.status_code(), Some(403));

    let out = parse_outbound(&handler.handle(&options_request(allowed, "acl-3"), allowed));
    assert_eq!(out.first().expect("allowed").1.status_code(), Some(200));

    let rule = AclRule::parse("allow 2001:db8::/32").expect("parse v6 acl");
    assert!(rule.matches("2001:db8::10".parse().unwrap()));
    assert!(AclRule::parse("bogus 10.0.0.0/8").is_err());
}

#[test]
fn rate_limit_per_ip_returns_429_with_retry_after() {
    let handler = setup(
        EndpointStore::new(),
        SecurityPolicy::new().with_rate_limit(2, 0.1),
    );
    let source = addr([198, 51, 100, 20], 5060);
    let other = addr([198, 51, 100, 21], 5060);

    for index in 0..2 {
        let out = parse_outbound(
            &handler.handle(&options_request(source, &format!("rl-ip-{index}")), source),
        );
        assert_eq!(
            out.first().expect("allowed request").1.status_code(),
            Some(200)
        );
    }

    let out = parse_outbound(&handler.handle(&options_request(source, "rl-ip-3"), source));
    let (target, resp) = out.first().expect("rate limited response");
    assert_eq!(*target, source);
    assert_eq!(resp.status_code(), Some(429));
    let retry_after = resp
        .header("Retry-After")
        .and_then(|value| value.parse::<u64>().ok())
        .expect("Retry-After header");
    assert!(retry_after >= 1);

    let out = parse_outbound(&handler.handle(&options_request(other, "rl-ip-other"), other));
    assert_eq!(
        out.first().expect("independent bucket").1.status_code(),
        Some(200)
    );
}

#[test]
fn rate_limit_per_endpoint_applies_across_source_ips() {
    let handler = setup(
        EndpointStore::new(),
        SecurityPolicy::new().with_rate_limit(2, 0.0),
    );
    let peer1 = addr([192, 0, 2, 1], 5060);
    let peer2 = addr([192, 0, 2, 2], 5060);
    let peer3 = addr([192, 0, 2, 3], 5060);

    for (peer, call_id) in [(peer1, "reg-ep-1"), (peer2, "reg-ep-2")] {
        let out = parse_outbound(
            &handler.handle(&register_request(peer, "alice", call_id, 1, None), peer),
        );
        assert_eq!(
            out.first().expect("allowed register").1.status_code(),
            Some(200)
        );
    }

    let out = parse_outbound(&handler.handle(
        &register_request(peer3, "alice", "reg-ep-3", 1, None),
        peer3,
    ));
    assert_eq!(
        out.first().expect("endpoint limited").1.status_code(),
        Some(429)
    );

    let out = parse_outbound(&handler.handle(
        &register_request(peer3, "bob", "reg-bob-ep", 1, None),
        peer3,
    ));
    assert_eq!(
        out.first().expect("other endpoint allowed").1.status_code(),
        Some(200)
    );
}

#[test]
fn fail2ban_bans_after_repeated_bad_credentials() {
    let handler = setup(
        accounts_with("alice", "secret"),
        SecurityPolicy::new().with_fail2ban(2, Duration::from_secs(60), Duration::from_secs(60)),
    );
    let source = addr([203, 0, 113, 50], 5060);
    let other = addr([203, 0, 113, 51], 5060);

    let out = parse_outbound(&handler.handle(
        &register_request(source, "alice", "f2b-reg", 1, None),
        source,
    ));
    assert_eq!(out.first().expect("challenge").1.status_code(), Some(401));
    let challenge = parse_challenge(
        out.first()
            .expect("challenge")
            .1
            .header("WWW-Authenticate")
            .expect("header"),
    )
    .expect("challenge parses");
    let ha1 = md5_hex("alice:pbx.local:wrong-password");
    let ha2 = md5_hex("REGISTER:sip:127.0.0.1:5060");
    let bad_auth = format!(
        "Digest username=\"alice\", realm=\"{}\", nonce=\"{}\", \
         uri=\"sip:127.0.0.1:5060\", response=\"{}\", algorithm=MD5, qop=auth, \
         nc=00000001, cnonce=\"cnonce-wrong\"",
        challenge.realm,
        challenge.nonce,
        md5_hex(&format!(
            "{ha1}:{}:00000001:cnonce-wrong:auth:{ha2}",
            challenge.nonce
        ))
    );

    let out = parse_outbound(&handler.handle(
        &register_request(source, "alice", "f2b-reg", 2, Some(&bad_auth)),
        source,
    ));
    assert_eq!(
        out.first().expect("first bad auth").1.status_code(),
        Some(401)
    );
    let out = parse_outbound(&handler.handle(
        &register_request(source, "alice", "f2b-reg", 3, Some(&bad_auth)),
        source,
    ));
    assert_eq!(
        out.first().expect("second bad auth").1.status_code(),
        Some(401)
    );

    let out = parse_outbound(&handler.handle(&options_request(source, "f2b-banned"), source));
    assert_eq!(
        out.first().expect("banned response").1.status_code(),
        Some(403)
    );

    let out = parse_outbound(&handler.handle(&options_request(other, "f2b-other"), other));
    assert_eq!(
        out.first().expect("other source").1.status_code(),
        Some(200)
    );

    let event = SecurityEvent::AuthFailed {
        ip: source.ip(),
        username: Some("alice".to_string()),
    };
    assert_eq!(
        event.log_line(),
        "SECURITY auth_failure ip=203.0.113.50 username=alice"
    );
}
