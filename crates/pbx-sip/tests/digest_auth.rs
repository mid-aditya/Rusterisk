use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use pbx_core::accounts::{Aor, Auth, AuthScheme, Endpoint, EndpointStore};
use pbx_core::registry::Registry;
use pbx_sip::digest::parse_challenge;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::tenant::TenantSip;
use pbx_sip::{Outbound, SipHandler, SipMessage};
use sha2::Digest as _;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn accounts_with(user: &str, password: &str, scheme: AuthScheme) -> EndpointStore {
    let store = EndpointStore::new();
    let auth_id = format!("auth-{user}");
    let endpoint_id = format!("ep-{user}");
    store
        .add_auth(
            Auth::new(&auth_id, user, password)
                .with_realm("pbx.local")
                .with_scheme(scheme),
        )
        .expect("add auth");
    store
        .add_endpoint(
            Endpoint::new(&endpoint_id)
                .with_aor(user)
                .with_auth(auth_id),
        )
        .expect("add endpoint");
    store
        .add_aor(Aor::new(user, &endpoint_id))
        .expect("add aor");
    store
}

fn setup(store: EndpointStore) -> SipHandler {
    let (registry, _events) = Registry::new();
    SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(store)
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

fn hash_hex(scheme: AuthScheme, input: &str) -> String {
    match scheme {
        AuthScheme::Md5 => hex::encode(md5::Md5::digest(input.as_bytes())),
        AuthScheme::Sha256 => hex::encode(sha2::Sha256::digest(input.as_bytes())),
        AuthScheme::Sha512_256 => hex::encode(sha2::Sha512_256::digest(input.as_bytes())),
    }
}

fn digest_header(
    scheme: AuthScheme,
    username: &str,
    password: &str,
    realm: &str,
    nonce: &str,
    method: &str,
    uri: &str,
) -> String {
    let ha1 = hash_hex(scheme, &format!("{username}:{realm}:{password}"));
    let ha2 = hash_hex(scheme, &format!("{method}:{uri}"));
    let nc = "00000001";
    let cnonce = "cnonce-test";
    let qop = "auth";
    let response = hash_hex(scheme, &format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}"));
    format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", \
         uri=\"{uri}\", response=\"{response}\", algorithm={}, qop={qop}, \
         nc={nc}, cnonce=\"{cnonce}\"",
        scheme.as_str()
    )
}

fn challenge_from_response(resp: &SipMessage) -> pbx_sip::digest::DigestChallenge {
    parse_challenge(
        resp.header("WWW-Authenticate")
            .expect("challenge header present"),
    )
    .expect("valid digest challenge")
}

fn invite_request(
    caller: SocketAddr,
    caller_user: &str,
    target: &str,
    call_id: &str,
    cseq: u32,
    authorization: Option<&str>,
) -> Vec<u8> {
    let from = format!("<sip:{caller_user}@localhost>;tag=caller-{call_id}");
    let to = format!("<sip:{target}@localhost>");
    let contact = format!("<sip:{caller_user}@{caller}>");
    let uri = format!("sip:{target}@localhost");
    let mut extra = Vec::new();
    if let Some(auth) = authorization {
        extra.push(("Authorization", auth));
    }
    raw_request(
        "INVITE",
        &uri,
        &from,
        &to,
        call_id,
        cseq,
        Some(&contact),
        &extra,
    )
}

#[test]
fn tenant_registrations_and_routes_are_independent_with_overlapping_extensions() {
    fn tenant(port: u16, password: &str) -> TenantSip {
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        TenantSip::new(
            loopback(port),
            ip,
            ip,
            ["1001", "1002"].map(|extension| {
                (
                    extension.to_string(),
                    Auth::new(extension, extension, password).with_scheme(AuthScheme::Sha256),
                )
            }),
        )
        .expect("tenant accounts")
    }

    fn register(tenant: &TenantSip, peer: SocketAddr, password: &str) -> u16 {
        let response = parse_outbound(&tenant.handle_udp(
            &register_request(peer, "1001", "same-registration", 1, None),
            peer,
        ));
        let challenge = challenge_from_response(&response[0].1);
        let header = digest_header(
            AuthScheme::Sha256,
            "1001",
            password,
            &challenge.realm,
            &challenge.nonce,
            "REGISTER",
            "sip:127.0.0.1:5060",
        );
        parse_outbound(&tenant.handle_udp(
            &register_request(peer, "1001", "same-registration", 2, Some(&header)),
            peer,
        ))[0]
            .1
            .status_code()
            .unwrap()
    }

    fn invite(
        tenant: &TenantSip,
        peer: SocketAddr,
        password: &str,
    ) -> Vec<(SocketAddr, SipMessage)> {
        let response = parse_outbound(&tenant.handle_udp(
            &invite_request(peer, "1002", "1001", "same-call", 1, None),
            peer,
        ));
        let challenge = challenge_from_response(&response[0].1);
        let header = digest_header(
            AuthScheme::Sha256,
            "1002",
            password,
            &challenge.realm,
            &challenge.nonce,
            "INVITE",
            "sip:1001@localhost",
        );
        parse_outbound(&tenant.handle_udp(
            &invite_request(peer, "1002", "1001", "same-call", 2, Some(&header)),
            peer,
        ))
    }

    let a = tenant(5060, "tenant-a-test");
    let b = tenant(5061, "tenant-b-test");
    let (peer_a, peer_b, caller) = (loopback(5201), loopback(5202), loopback(5203));
    assert_eq!(register(&a, peer_a, "tenant-a-test"), 200);
    assert_eq!(register(&b, peer_b, "tenant-a-test"), 401);
    let not_found = invite(&b, caller, "tenant-b-test");
    assert_eq!(not_found.len(), 1);
    assert_eq!(not_found[0].0, caller);
    assert_eq!(not_found[0].1.status_code(), Some(404));
    assert_eq!(register(&b, peer_b, "tenant-b-test"), 200);

    for (tenant, password, expected_peer) in
        [(&a, "tenant-a-test", peer_a), (&b, "tenant-b-test", peer_b)]
    {
        let invites: Vec<_> = invite(tenant, caller, password)
            .into_iter()
            .filter_map(|(addr, sip)| (sip.method() == Some(&Method::Invite)).then_some(addr))
            .collect();
        assert_eq!(invites, vec![expected_peer]);
    }

    for request in [
        register_request(caller, "9999", "unknown-registration", 1, None),
        invite_request(caller, "9999", "1001", "unknown-call", 1, None),
    ] {
        let rejected = parse_outbound(&a.handle_udp(&request, caller));
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].1.status_code(), Some(403));
    }
}

#[test]
fn register_challenges_md5_and_accepts_valid_authorization() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let peer = loopback(5200);

    let out =
        parse_outbound(&handler.handle(&register_request(peer, "alice", "reg-md5", 1, None), peer));
    let (addr, resp) = out.first().expect("401 challenge");
    assert_eq!(*addr, peer);
    assert_eq!(resp.status_code(), Some(401));
    let challenge = challenge_from_response(resp);
    assert_eq!(challenge.realm, "pbx.local");
    assert_eq!(challenge.algorithm, "MD5");
    assert_eq!(challenge.qop.as_deref(), Some("auth"));

    let uri = "sip:127.0.0.1:5060";
    let auth = digest_header(
        AuthScheme::Md5,
        "alice",
        "secret",
        "pbx.local",
        &challenge.nonce,
        "REGISTER",
        uri,
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-md5", 2, Some(&auth)),
        peer,
    ));
    let (addr, resp) = out.first().expect("200 after auth");
    assert_eq!(*addr, peer);
    assert_eq!(resp.status_code(), Some(200));
    assert!(resp
        .header("Contact")
        .unwrap_or("")
        .contains(&peer.to_string()));

    let carol = loopback(5100);
    let invite = invite_request(carol, "carol", "alice", "call-after-auth", 1, None);
    let out = parse_outbound(&handler.handle(&invite, carol));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == peer && msg.method() == Some(&Method::Invite)));
}

#[test]
fn register_with_wrong_password_rejected_and_not_registered() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let peer = loopback(5200);

    let out = parse_outbound(
        &handler.handle(&register_request(peer, "alice", "reg-wrong", 1, None), peer),
    );
    let resp = &out.first().expect("challenge").1;
    let challenge = challenge_from_response(resp);

    let auth = digest_header(
        AuthScheme::Md5,
        "alice",
        "wrong-password",
        "pbx.local",
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-wrong", 2, Some(&auth)),
        peer,
    ));
    let (_, resp) = out.first().expect("401 after wrong password");
    assert_eq!(resp.status_code(), Some(401));

    let caller = loopback(5100);
    let invite = invite_request(caller, "carol", "alice", "call-no-reg", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    assert!(out.iter().any(|(_, msg)| msg.status_code() == Some(404)));
}

#[test]
fn register_sha256_challenge_and_response() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Sha256));
    let peer = loopback(5200);

    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-sha256", 1, None),
        peer,
    ));
    let resp = &out.first().expect("challenge").1;
    let challenge = challenge_from_response(resp);
    assert_eq!(challenge.algorithm, "SHA-256");

    let md5_attempt = digest_header(
        AuthScheme::Md5,
        "alice",
        "secret",
        "pbx.local",
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-sha256", 2, Some(&md5_attempt)),
        peer,
    ));
    assert_eq!(
        out.first().expect("rejected MD5").1.status_code(),
        Some(401)
    );

    let sha_attempt = digest_header(
        AuthScheme::Sha256,
        "alice",
        "secret",
        "pbx.local",
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-sha256", 2, Some(&sha_attempt)),
        peer,
    ));
    assert_eq!(
        out.first().expect("accepted SHA-256").1.status_code(),
        Some(200)
    );
}

#[test]
fn invite_challenges_authenticated_caller_and_strips_authorization_forward() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let caller = loopback(5100);
    let callee = loopback(5300);

    let out = parse_outbound(
        &handler.handle(&register_request(callee, "bob", "reg-bob", 1, None), callee),
    );
    assert_eq!(
        out.first().expect("bob registration").1.status_code(),
        Some(200)
    );

    let invite = invite_request(caller, "alice", "bob", "call-invite-auth", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let (addr, resp) = out.first().expect("401 challenge for INVITE");
    assert_eq!(*addr, caller);
    assert_eq!(resp.status_code(), Some(401));
    assert!(out
        .iter()
        .all(|(_, msg)| !(msg.is_request() && msg.method() == Some(&Method::Invite))));
    let challenge = challenge_from_response(resp);

    let auth = digest_header(
        AuthScheme::Md5,
        "alice",
        "secret",
        "pbx.local",
        &challenge.nonce,
        "INVITE",
        "sip:bob@localhost",
    );
    let invite = invite_request(caller, "alice", "bob", "call-invite-auth", 2, Some(&auth));
    let out = parse_outbound(&handler.handle(&invite, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(100)));
    let (addr, forwarded) = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg))
        .expect("authenticated INVITE forwarded");
    assert_eq!(addr, callee);
    assert!(forwarded.header("Authorization").is_none());
}

#[test]
fn unknown_nonce_is_rejected_with_stale_challenge() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let peer = loopback(5200);

    let auth = digest_header(
        AuthScheme::Md5,
        "alice",
        "secret",
        "pbx.local",
        "unknown-nonce",
        "REGISTER",
        "sip:127.0.0.1:5060",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-stale", 1, Some(&auth)),
        peer,
    ));
    let resp = &out.first().expect("401 for unknown nonce").1;
    assert_eq!(resp.status_code(), Some(401));
    assert!(resp
        .header("WWW-Authenticate")
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("stale=true"));

    let caller = loopback(5100);
    let invite = invite_request(caller, "carol", "alice", "call-stale", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    assert!(out.iter().any(|(_, msg)| msg.status_code() == Some(404)));
}
