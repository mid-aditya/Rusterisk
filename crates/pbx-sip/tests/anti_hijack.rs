use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use md5::Md5;
use pbx_core::accounts::{Aor, Auth, AuthScheme, Endpoint, EndpointStore};
use pbx_core::registry::Registry;
use pbx_sip::digest::{parse_challenge, DigestChallenge};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{Outbound, SipHandler, SipMessage};
use sha2::Digest as _;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn accounts_with(user: &str, password: &str, scheme: AuthScheme) -> EndpointStore {
    let store = EndpointStore::new();
    add_account(&store, user, password, scheme);
    store
}

fn add_account(store: &EndpointStore, user: &str, password: &str, scheme: AuthScheme) {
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

fn register_with_contact(
    user: &str,
    call_id: &str,
    cseq: u32,
    contact: &str,
    authorization: Option<&str>,
) -> Vec<u8> {
    let from = format!("<sip:{user}@localhost>;tag=reg-{user}");
    let to = format!("<sip:{user}@localhost>");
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
        Some(contact),
        &extra,
        "",
    )
}

fn register_request(
    peer: SocketAddr,
    user: &str,
    call_id: &str,
    cseq: u32,
    authorization: Option<&str>,
) -> Vec<u8> {
    let contact = format!("<sip:{user}@{peer}>");
    register_with_contact(user, call_id, cseq, &contact, authorization)
}

fn invite_request(
    caller: SocketAddr,
    caller_user: &str,
    target: &str,
    call_id: &str,
    cseq: u32,
    authorization: Option<&str>,
) -> Vec<u8> {
    let from = format!("<sip:{caller_user}@localhost>;tag=caller-tag");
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
        "",
    )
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
    for (name, value) in extra {
        s.push_str(&format!("{name}: {value}\r\n"));
    }
    s.push_str("Content-Length: 0\r\n\r\n");
    s.into_bytes()
}

fn hash_hex(scheme: AuthScheme, input: &str) -> String {
    match scheme {
        AuthScheme::Md5 => hex::encode(Md5::digest(input.as_bytes())),
        AuthScheme::Sha256 => hex::encode(sha2::Sha256::digest(input.as_bytes())),
        AuthScheme::Sha512_256 => hex::encode(sha2::Sha512_256::digest(input.as_bytes())),
    }
}

#[allow(clippy::too_many_arguments)]
fn digest_header_with(
    scheme: AuthScheme,
    username: &str,
    password: &str,
    realm: &str,
    nonce: &str,
    method: &str,
    uri: &str,
    nc: &str,
    cnonce: &str,
) -> String {
    let ha1 = hash_hex(scheme, &format!("{username}:{realm}:{password}"));
    let ha2 = hash_hex(scheme, &format!("{method}:{uri}"));
    let qop = "auth";
    let response = hash_hex(scheme, &format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}"));
    format!(
        "Digest username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", \
         uri=\"{uri}\", response=\"{response}\", algorithm={}, qop={qop}, \
         nc={nc}, cnonce=\"{cnonce}\"",
        scheme.as_str()
    )
}

fn challenge_from_response(resp: &SipMessage) -> DigestChallenge {
    parse_challenge(
        resp.header("WWW-Authenticate")
            .expect("challenge header present"),
    )
    .expect("valid digest challenge")
}

fn first_challenge(
    handler: &SipHandler,
    peer: SocketAddr,
    user: &str,
    call_id: &str,
) -> DigestChallenge {
    let out =
        parse_outbound(&handler.handle(&register_request(peer, user, call_id, 1, None), peer));
    let resp = &out.first().expect("challenge response").1;
    assert_eq!(resp.status_code(), Some(401));
    challenge_from_response(resp)
}

fn md5_auth_for_register(
    handler: &SipHandler,
    peer: SocketAddr,
    user: &str,
    password: &str,
    call_id: &str,
) -> String {
    let challenge = first_challenge(handler, peer, user, call_id);
    digest_header_with(
        AuthScheme::Md5,
        user,
        password,
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000001",
        "cnonce-test",
    )
}

fn register_callee(handler: &SipHandler, callee: SocketAddr) {
    let out = parse_outbound(
        &handler.handle(&register_request(callee, "bob", "reg-bob", 1, None), callee),
    );
    assert_eq!(
        out.first()
            .expect("bob registration response")
            .1
            .status_code(),
        Some(200)
    );
}

#[test]
fn unauthenticated_reregister_cannot_replace_binding() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let original = loopback(5200);
    let attacker = loopback(5400);
    let caller = loopback(5100);

    let auth = md5_auth_for_register(&handler, original, "alice", "secret", "reg-legit");
    let out = parse_outbound(&handler.handle(
        &register_request(original, "alice", "reg-legit", 2, Some(&auth)),
        original,
    ));
    assert_eq!(
        out.first().expect("legit registration").1.status_code(),
        Some(200)
    );

    let out = parse_outbound(&handler.handle(
        &register_request(attacker, "alice", "reg-attack", 1, None),
        attacker,
    ));
    assert_eq!(
        out.first().expect("attacker response").1.status_code(),
        Some(401)
    );

    let invite = invite_request(caller, "carol", "alice", "call-legit", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![original]);
}

#[test]
fn credential_for_different_username_cannot_register_another_aor() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let peer = loopback(5200);

    let challenge = first_challenge(&handler, peer, "alice", "reg-other-user");
    let auth = digest_header_with(
        AuthScheme::Md5,
        "bob",
        "bob-secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000001",
        "cnonce-test",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-other-user", 2, Some(&auth)),
        peer,
    ));
    assert_eq!(
        out.first().expect("rejected response").1.status_code(),
        Some(401)
    );

    let caller = loopback(5100);
    let invite = invite_request(caller, "carol", "alice", "call-unregistered", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    assert!(out.iter().any(|(_, msg)| msg.status_code() == Some(404)));
}

#[test]
fn digest_is_bound_to_method_uri_and_realm() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let peer = loopback(5200);
    let challenge = first_challenge(&handler, peer, "alice", "reg-binding");
    let uri = "sip:127.0.0.1:5060";

    let bad_uri = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:evil.local",
        "00000001",
        "cnonce-uri",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-binding", 2, Some(&bad_uri)),
        peer,
    ));
    assert_eq!(out.first().expect("bad uri").1.status_code(), Some(401));

    let bad_method = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "INVITE",
        uri,
        "00000001",
        "cnonce-method",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-binding", 2, Some(&bad_method)),
        peer,
    ));
    assert_eq!(out.first().expect("bad method").1.status_code(), Some(401));

    let bad_realm = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        "evil.local",
        &challenge.nonce,
        "REGISTER",
        uri,
        "00000001",
        "cnonce-realm",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-binding", 2, Some(&bad_realm)),
        peer,
    ));
    assert_eq!(out.first().expect("bad realm").1.status_code(), Some(401));

    let valid = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        uri,
        "00000001",
        "cnonce-valid",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(peer, "alice", "reg-binding", 2, Some(&valid)),
        peer,
    ));
    assert_eq!(
        out.first().expect("valid digest").1.status_code(),
        Some(200)
    );
}

#[test]
fn replayed_qop_authorization_cannot_rebind_contact() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let original = loopback(5200);
    let attacker = loopback(5400);
    let caller = loopback(5100);

    let challenge = first_challenge(&handler, original, "alice", "reg-replay");
    let auth = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000001",
        "cnonce-replay",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(original, "alice", "reg-replay", 2, Some(&auth)),
        original,
    ));
    assert_eq!(out.first().expect("first use").1.status_code(), Some(200));

    let out = parse_outbound(&handler.handle(
        &register_request(attacker, "alice", "reg-replay-attacker", 1, Some(&auth)),
        attacker,
    ));
    assert_eq!(
        out.first().expect("replayed response").1.status_code(),
        Some(401)
    );

    let invite = invite_request(caller, "carol", "alice", "call-after-replay", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![original]);
}

#[test]
fn incrementing_nc_allows_authenticated_rebind_with_same_nonce() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let original = loopback(5200);
    let moved = loopback(5400);
    let caller = loopback(5100);
    let contact = format!("<sip:alice@{original}>");

    let challenge = first_challenge(&handler, original, "alice", "reg-nc");
    let first = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000001",
        "cnonce-nc",
    );
    let out = parse_outbound(&handler.handle(
        &register_with_contact("alice", "reg-nc", 2, &contact, Some(&first)),
        original,
    ));
    assert_eq!(out.first().expect("first nc").1.status_code(), Some(200));

    let second = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "secret",
        &challenge.realm,
        &challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000002",
        "cnonce-nc",
    );
    let out = parse_outbound(&handler.handle(
        &register_with_contact("alice", "reg-nc-moved", 1, &contact, Some(&second)),
        moved,
    ));
    assert_eq!(out.first().expect("second nc").1.status_code(), Some(200));

    let invite = invite_request(caller, "carol", "alice", "call-moved", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forks: Vec<SocketAddr> = out
        .iter()
        .filter(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, _)| *addr)
        .collect();
    assert_eq!(forks, vec![moved]);
}

#[test]
fn legacy_no_qop_authorization_cannot_be_replayed() {
    let handler = setup(accounts_with("alice", "secret", AuthScheme::Md5));
    let original = loopback(5200);
    let attacker = loopback(5400);
    let uri = "sip:127.0.0.1:5060";
    let challenge = first_challenge(&handler, original, "alice", "reg-legacy");
    let ha1 = hash_hex(
        AuthScheme::Md5,
        &format!("alice:{}:secret", challenge.realm),
    );
    let ha2 = hash_hex(AuthScheme::Md5, &format!("REGISTER:{uri}"));
    let response = hash_hex(AuthScheme::Md5, &format!("{ha1}:{}:{ha2}", challenge.nonce));
    let auth = format!(
        "Digest username=\"alice\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", \
         response=\"{response}\", algorithm=MD5",
        challenge.realm, challenge.nonce
    );
    let out = parse_outbound(&handler.handle(
        &register_request(original, "alice", "reg-legacy", 2, Some(&auth)),
        original,
    ));
    assert_eq!(out.first().expect("legacy auth").1.status_code(), Some(200));

    let out = parse_outbound(&handler.handle(
        &register_request(attacker, "alice", "reg-legacy-attacker", 1, Some(&auth)),
        attacker,
    ));
    let resp = &out.first().expect("legacy replay response").1;
    assert_eq!(resp.status_code(), Some(401));
    assert!(resp
        .header("WWW-Authenticate")
        .unwrap_or("")
        .to_ascii_lowercase()
        .contains("stale=true"));
}

#[test]
fn spoofed_identity_cannot_use_another_users_credential_for_invite() {
    let store = EndpointStore::new();
    add_account(&store, "alice", "alice-secret", AuthScheme::Md5);
    add_account(&store, "bob", "bob-secret", AuthScheme::Md5);
    let handler = setup(store);
    let caller = loopback(5100);
    let callee = loopback(5300);

    let bob_challenge = first_challenge(&handler, callee, "bob", "reg-bob");
    let bob_auth = digest_header_with(
        AuthScheme::Md5,
        "bob",
        "bob-secret",
        &bob_challenge.realm,
        &bob_challenge.nonce,
        "REGISTER",
        "sip:127.0.0.1:5060",
        "00000001",
        "cnonce-bob-reg",
    );
    let out = parse_outbound(&handler.handle(
        &register_request(callee, "bob", "reg-bob", 2, Some(&bob_auth)),
        callee,
    ));
    assert_eq!(
        out.first().expect("bob registration").1.status_code(),
        Some(200)
    );

    let invite_raw = invite_request(caller, "alice", "bob", "call-spoof", 1, None);
    let out = parse_outbound(&handler.handle(&invite_raw, caller));
    let resp = &out.first().expect("alice challenge").1;
    assert_eq!(resp.status_code(), Some(401));
    let challenge = challenge_from_response(resp);

    let bob_credential = digest_header_with(
        AuthScheme::Md5,
        "bob",
        "bob-secret",
        &challenge.realm,
        &challenge.nonce,
        "INVITE",
        "sip:bob@localhost",
        "00000001",
        "cnonce-spoof",
    );
    let spoofed = invite_request(
        caller,
        "alice",
        "bob",
        "call-spoof",
        2,
        Some(&bob_credential),
    );
    let out = parse_outbound(&handler.handle(&spoofed, caller));
    assert!(out
        .iter()
        .all(|(_, msg)| !(msg.is_request() && msg.method() == Some(&Method::Invite))));
    assert_eq!(
        out.first()
            .expect("spoofed invite rejected")
            .1
            .status_code(),
        Some(401)
    );

    let valid = digest_header_with(
        AuthScheme::Md5,
        "alice",
        "alice-secret",
        &challenge.realm,
        &challenge.nonce,
        "INVITE",
        "sip:bob@localhost",
        "00000001",
        "cnonce-spoof",
    );
    let legit = invite_request(caller, "alice", "bob", "call-spoof", 2, Some(&valid));
    let out = parse_outbound(&handler.handle(&legit, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)));
}

#[test]
fn forged_200_ok_from_unknown_source_is_ignored() {
    let handler = setup(EndpointStore::new());
    let caller = loopback(5100);
    let callee = loopback(5200);
    let attacker = loopback(5400);
    register_callee(&handler, callee);

    let invite = invite_request(caller, "alice", "bob", "call-forged-200", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forwarded = out
        .iter()
        .find(|(addr, msg)| {
            *addr == callee && msg.is_request() && msg.method() == Some(&Method::Invite)
        })
        .map(|(_, msg)| msg.clone())
        .expect("INVITE forwarded to bob");

    let forged = response_from_request(200, "OK", &forwarded, "attacker-tag", &[]);
    let out = parse_outbound(&handler.handle(&forged, attacker));
    assert!(out.is_empty(), "forged 200 OK must not be forwarded");

    let legit = response_from_request(200, "OK", &forwarded, "callee-ok", &[]);
    let out = parse_outbound(&handler.handle(&legit, callee));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[test]
fn forged_bye_from_unknown_source_does_not_terminate_call() {
    let handler = setup(EndpointStore::new());
    let caller = loopback(5100);
    let callee = loopback(5200);
    let attacker = loopback(5400);
    register_callee(&handler, callee);

    let invite = invite_request(caller, "alice", "bob", "call-forged-bye", 1, None);
    let out = parse_outbound(&handler.handle(&invite, caller));
    let forwarded = out
        .iter()
        .find(|(addr, msg)| {
            *addr == callee && msg.is_request() && msg.method() == Some(&Method::Invite)
        })
        .map(|(_, msg)| msg.clone())
        .expect("INVITE forwarded to bob");
    let ok = response_from_request(200, "OK", &forwarded, "callee-forged-bye", &[]);
    let out = parse_outbound(&handler.handle(&ok, callee));
    let ok_to_caller = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK forwarded to caller");
    let to_tag = ok_to_caller
        .header("To")
        .and_then(|to| {
            to.split(';')
                .find_map(|part| part.trim().strip_prefix("tag="))
                .map(str::to_owned)
        })
        .expect("caller-facing To tag");

    let from = "<sip:alice@localhost>;tag=caller-tag";
    let to = format!("<sip:bob@localhost>;tag={to_tag}");
    let forged_bye = raw_request(
        "BYE",
        "sip:bob@localhost",
        from,
        &to,
        "call-forged-bye",
        2,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&forged_bye, attacker));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == attacker && msg.status_code() == Some(403)));
    assert!(out
        .iter()
        .all(|(_, msg)| !(msg.is_request() && msg.method() == Some(&Method::Bye))));

    let legit_bye = raw_request(
        "BYE",
        "sip:bob@localhost",
        from,
        &to,
        "call-forged-bye",
        2,
        None,
        &[],
        "",
    );
    let out = parse_outbound(&handler.handle(&legit_bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Bye)));
}
