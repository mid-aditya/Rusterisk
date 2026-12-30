use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use pbx_core::registry::Registry;
use pbx_license::{LicenseClaims, LicenseKeypair, LicenseManager, LicensePolicy};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{CallControlError, Outbound, SharedCallAdmission, SipHandler, SipMessage};

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup(license: Option<Arc<LicenseManager>>) -> SipHandler {
    let (registry, _events) = Registry::new();
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    );
    match license {
        Some(license) => handler.with_license(license),
        None => handler,
    }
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

fn signed_license(claims: LicenseClaims) -> Arc<LicenseManager> {
    let keypair = LicenseKeypair::generate().expect("keypair");
    let token = keypair.sign(&claims).expect("sign");
    Arc::new(LicenseManager::new(LicensePolicy {
        public_key: Some(keypair.public_key_hex()),
        token: Some(token),
        trial_days: 30,
        grace_days: 7,
        enforce: true,
    }))
}

#[test]
fn expired_trial_rejects_new_invite_but_keeps_registering() {
    let manager = Arc::new(
        LicenseManager::new(LicensePolicy {
            trial_days: 1,
            grace_days: 0,
            ..LicensePolicy::default()
        })
        .with_trial_started_at(Some(SystemTime::now() - Duration::from_secs(10 * 86_400))),
    );
    let handler = setup(Some(manager));
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-expired"), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(403)));
    assert!(
        !out.iter()
            .any(|(_, msg)| msg.method() == Some(&Method::Invite)),
        "INVITE must not be forwarded with an expired license"
    );
}

#[test]
fn license_concurrent_call_limit_rejects_then_recovers_after_bye() {
    let mut claims = LicenseClaims::new("lic-limit", "Acme", 1_700_000_000, None);
    claims.limits.max_concurrent_calls = Some(1);
    let handler = setup(Some(signed_license(claims)));
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let ok_to_caller = established_call(&handler, caller, callee, "call-first");
    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-second"), caller));
    let (_, rejected) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(503))
        .expect("second call rejected by license limit");
    assert_eq!(rejected.header("Retry-After"), Some("1"));
    assert!(!out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)));

    let to_header = ok_to_caller.header("To").expect("To header").to_string();
    let bye = format!(
        "BYE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: {to_header}\r\n\
         Call-ID: call-first\r\n\
         CSeq: 2 BYE\r\n\
         Content-Length: 0\r\n\r\n",
        new_branch()
    )
    .into_bytes();
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));

    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-third"), caller));
    assert!(
        out.iter()
            .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)),
        "new call accepted after the limit slot is freed"
    );
}

#[test]
fn shared_limit_serializes_admission_and_releases_capacity_across_scopes() {
    let mut claims = LicenseClaims::new("lic-shared", "Acme", 1_700_000_000, None);
    claims.limits.max_concurrent_calls = Some(1);
    let license = signed_license(claims);
    let admission = Arc::new(SharedCallAdmission::default());
    let a = setup(Some(license.clone())).with_shared_call_admission(admission.clone());
    let b = setup(Some(license)).with_shared_call_admission(admission);
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&a, "bob", callee);
    register_user(&b, "bob", callee);
    let barrier = std::sync::Barrier::new(2);
    let invoke = |handler: &SipHandler| {
        barrier.wait();
        parse_outbound(&handler.handle(&invite_raw(caller, "bob", "shared-call"), caller))
    };
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| invoke(&a));
        let second = scope.spawn(|| invoke(&b));
        [first.join().unwrap(), second.join().unwrap()]
    });
    let forwarded = |result: &[(SocketAddr, SipMessage)]| {
        result
            .iter()
            .find(|(_, message)| message.method() == Some(&Method::Invite))
            .map(|(_, msg)| msg.clone())
    };
    let (winner, loser, invite, rejected) = if let Some(invite) = forwarded(&results[0]) {
        (&a, &b, invite, &results[1])
    } else {
        (
            &b,
            &a,
            forwarded(&results[1]).expect("exactly one winner"),
            &results[0],
        )
    };
    assert!(forwarded(rejected).is_none());
    assert!(rejected
        .iter()
        .any(|(_, message)| message.status_code() == Some(503)));
    let ok = parse_outbound(&winner.handle(&answer_from_request(&invite, "answered"), callee));
    let (_, ok) = ok
        .iter()
        .find(|(_, message)| message.status_code() == Some(200))
        .unwrap();
    let mut bye = SipMessage::new_request(Method::Bye, "sip:bob@localhost");
    bye.set_header(
        "Via",
        &format!("SIP/2.0/UDP {caller};branch={}", new_branch()),
    );
    bye.set_header("From", "<sip:alice@localhost>;tag=caller-tag");
    bye.set_header("To", ok.header("To").unwrap());
    bye.set_header("Call-ID", "shared-call");
    bye.set_header("CSeq", "2 BYE");
    assert!(parse_outbound(&winner.handle(&bye.into_bytes(), caller))
        .iter()
        .any(|(_, msg)| msg.status_code() == Some(200)));
    assert!(forwarded(&parse_outbound(
        &loser.handle(&invite_raw(caller, "bob", "shared-call"), caller)
    ))
    .is_some());
}

#[tokio::test]
async fn invalid_token_blocks_invite_and_control_originate() {
    let keypair = LicenseKeypair::generate().expect("keypair");
    let valid_token = keypair
        .sign(&LicenseClaims::new("lic-1", "Acme", 1_700_000_000, None))
        .expect("sign");
    let other_key = LicenseKeypair::generate().expect("other keypair");
    let manager = Arc::new(LicenseManager::new(LicensePolicy {
        public_key: Some(other_key.public_key_hex()),
        token: Some(valid_token),
        ..LicensePolicy::default()
    }));
    let handler = setup(Some(manager));
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-bad-lic"), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(403)));

    let error = handler
        .control_originate("alice", "bob")
        .await
        .expect_err("originate blocked by invalid license");
    assert!(matches!(error, CallControlError::License(_)));
}

#[tokio::test]
async fn valid_license_allows_calls_and_originate() {
    let claims = LicenseClaims::new("lic-ok", "Acme", 1_700_000_000, None);
    let handler = setup(Some(signed_license(claims)));
    let caller = loopback(5100);
    let callee = loopback(5200);
    register_user(&handler, "bob", callee);

    let out = parse_outbound(&handler.handle(&invite_raw(caller, "bob", "call-ok"), caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == callee && msg.method() == Some(&Method::Invite)));

    let outcome = handler
        .control_originate("alice", "bob")
        .await
        .expect("originate allowed with valid license");
    assert!(outcome.outbound.iter().any(|item| item.addr == callee));
}
