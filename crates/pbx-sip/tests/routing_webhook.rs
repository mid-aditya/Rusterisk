use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_sip::message::{new_branch, parse_message, uri_user, Method};
use pbx_sip::{DialplanOptions, Outbound, SipHandler, WebhookRouter, WebhookRouterConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

struct TestWebhook {
    addr: SocketAddr,
    requests: mpsc::UnboundedReceiver<String>,
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn serve_webhook(status: u16, body: &str, delay: Duration) -> TestWebhook {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind webhook");
    let addr = listener.local_addr().expect("webhook addr");
    let (tx, requests) = mpsc::unbounded_channel();
    let body = body.to_string();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let tx = tx.clone();
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                let header_end = loop {
                    match socket.read(&mut chunk).await {
                        Ok(0) => break None,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if let Some(pos) = find_header_end(&buf) {
                                break Some(pos);
                            }
                        }
                        Err(_) => break None,
                    }
                };
                let Some(pos) = header_end else {
                    return;
                };
                let headers = String::from_utf8_lossy(&buf[..pos]).to_string();
                let content_len = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        if name.eq_ignore_ascii_case("content-length") {
                            value.trim().parse::<usize>().ok()
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0);
                let total = pos + 4 + content_len;
                while buf.len() < total {
                    match socket.read(&mut chunk).await {
                        Ok(0) => break,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        Err(_) => break,
                    }
                }
                let body_text =
                    String::from_utf8_lossy(&buf[pos + 4..total.min(buf.len())]).to_string();
                let _ = tx.send(body_text);
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    500 => "Internal Server Error",
                    _ => "OK",
                };
                let response = if status == 204 {
                    "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                } else {
                    format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    TestWebhook { addr, requests }
}

fn router_for(addr: SocketAddr, timeout_ms: u64) -> WebhookRouter {
    WebhookRouter::new(
        WebhookRouterConfig::new(format!("http://{addr}/route"))
            .with_timeout(Duration::from_millis(timeout_ms)),
    )
    .expect("webhook router")
}

fn setup(dialplan_text: &str, router: WebhookRouter) -> SipHandler {
    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    let mut alice = Endpoint::new("ep-alice").with_aor("alice");
    alice.context = Some("internal".to_string());
    accounts.add_endpoint(alice).expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
    for user in ["bob", "charlie"] {
        accounts
            .add_endpoint(Endpoint::new(format!("ep-{user}")).with_aor(user))
            .expect("endpoint");
        accounts
            .add_aor(Aor::new(user, format!("ep-{user}")))
            .expect("aor");
    }
    let dialplan = Parser::new(dialplan_text.to_string())
        .parse()
        .expect("dialplan parses");
    SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
    .with_dialplan(dialplan)
    .with_dialplan_options(DialplanOptions {
        default_context: "internal".to_string(),
        ..DialplanOptions::default()
    })
    .with_webhook_router(router)
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
}

fn register_user(handler: &SipHandler, user: &str, peer: SocketAddr) {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = handler.handle(raw.as_bytes(), peer);
    assert!(out.iter().any(|item| parse_message(&item.bytes)
        .ok()
        .is_some_and(|msg| msg.status_code() == Some(200))));
}

fn offer_sdp(port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0\r\n"
    )
}

fn make_invite(caller: SocketAddr, target: &str, call_id: &str, body: &str) -> Vec<u8> {
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn forwarded_invite(
    out: &[(SocketAddr, pbx_sip::SipMessage)],
) -> Option<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .cloned()
}

#[tokio::test]
async fn webhook_dial_decision_overrides_dialplan() {
    let webhook = serve_webhook(
        200,
        r#"{"action":"dial","destination":"bob"}"#,
        Duration::ZERO,
    )
    .await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 2_000),
    );
    let caller = loopback(5700);
    let bob = loopback(5800);
    let charlie = loopback(5900);
    register_user(&handler, "bob", bob);
    register_user(&handler, "charlie", charlie);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-hook",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let (addr, invite) = forwarded_invite(&out).expect("forwarded INVITE");
    assert_eq!(addr, bob, "webhook dial decision wins over dialplan");
    assert_eq!(
        uri_user(invite.request_uri().expect("request uri")).as_deref(),
        Some("bob")
    );
    assert!(
        !out.iter().any(|(addr, _)| *addr == charlie),
        "dialplan destination must not be dialed"
    );

    let mut requests = webhook.requests;
    let payload = timeout(Duration::from_secs(1), requests.recv())
        .await
        .expect("webhook request")
        .expect("request body");
    let json: serde_json::Value = serde_json::from_str(&payload).expect("json body");
    assert_eq!(json["call_id"], "call-hook");
    assert_eq!(json["from"], "alice");
    assert_eq!(json["to"], "500");
    assert_eq!(json["context"], "internal");
}

#[tokio::test]
async fn webhook_hangup_decision_rejects_call() {
    let webhook = serve_webhook(
        200,
        r#"{"action":"hangup","code":486,"reason":"Busy Here"}"#,
        Duration::ZERO,
    )
    .await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 2_000),
    );
    let caller = loopback(5700);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-hangup",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let rejected = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(486))
        .map(|(_, msg)| msg.clone())
        .expect("486 to caller");
    assert!(
        matches!(
            &rejected.start,
            pbx_sip::StartLine::Status { code: 486, reason, .. } if reason == "Busy Here"
        ),
        "webhook reason phrase is used"
    );
    assert!(
        forwarded_invite(&out).is_none(),
        "must not forward on hangup"
    );
}

#[tokio::test]
async fn webhook_error_falls_back_to_dialplan() {
    let webhook = serve_webhook(500, "boom", Duration::ZERO).await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 2_000),
    );
    let caller = loopback(5700);
    let charlie = loopback(5900);
    register_user(&handler, "charlie", charlie);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-fallback",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let (addr, _) = forwarded_invite(&out).expect("forwarded INVITE");
    assert_eq!(addr, charlie, "HTTP failure falls back to dialplan");
}

#[tokio::test]
async fn webhook_continue_falls_back_to_dialplan() {
    let webhook = serve_webhook(200, r#"{"action":"continue"}"#, Duration::ZERO).await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 2_000),
    );
    let caller = loopback(5700);
    let charlie = loopback(5900);
    register_user(&handler, "charlie", charlie);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-continue",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let (addr, _) = forwarded_invite(&out).expect("forwarded INVITE");
    assert_eq!(addr, charlie, "continue defers to dialplan");
}

#[tokio::test]
async fn webhook_timeout_falls_back_to_dialplan() {
    let webhook = serve_webhook(
        200,
        r#"{"action":"dial","destination":"bob"}"#,
        Duration::from_millis(500),
    )
    .await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 50),
    );
    let caller = loopback(5700);
    let charlie = loopback(5900);
    register_user(&handler, "charlie", charlie);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-timeout",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let (addr, _) = forwarded_invite(&out).expect("forwarded INVITE");
    assert_eq!(addr, charlie, "timeout falls back to dialplan");
}

#[tokio::test]
async fn webhook_playback_answers_locally() {
    let webhook = serve_webhook(200, r#"{"action":"playback","files":[]}"#, Duration::ZERO).await;
    let handler = setup(
        "[internal]\nexten => 500,1,Dial(SIP/charlie,30)\n",
        router_for(webhook.addr, 2_000),
    );
    let caller = loopback(5700);
    let audio = tokio::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("audio");
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(
                    caller,
                    "500",
                    "call-playback",
                    &offer_sdp(audio.local_addr().expect("addr").port()),
                ),
                caller,
            )
            .await,
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK for playback action");
    assert!(String::from_utf8_lossy(&ok.body).contains("m=audio "));
    assert!(forwarded_invite(&out).is_none());
}
