use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use pbx_api::{
    ApiKeyConfig, AuthConfig, AuthManager, CallController, MetricsConfig, MetricsExporter, Role,
    UserConfig, WsConfig, WsServer,
};
use pbx_core::registry::Registry;
use pbx_media::webrtc::WebRtcSfu;
use pbx_sip::SipHandler;
use serde_json::{json, Value};
use str0m::change::SdpAnswer;
use str0m::media::{Direction, MediaKind};
use str0m::RtcConfig as Str0mConfig;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as WsMessage;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "console-test-secret".to_string();
    config.jwt_expiry_secs = 3600;
    config.users.insert(
        "admin".to_string(),
        UserConfig {
            username: "admin".to_string(),
            password: "admin-pass".to_string(),
            name: "Administrator".to_string(),
            role: Role::Admin,
        },
    );
    config.users.insert(
        "agent".to_string(),
        UserConfig {
            username: "agent".to_string(),
            password: "agent-pass".to_string(),
            name: "Agent".to_string(),
            role: Role::Agent,
        },
    );
    config.users.insert(
        "viewer".to_string(),
        UserConfig {
            username: "viewer".to_string(),
            password: "view-pass".to_string(),
            name: "Viewer".to_string(),
            role: Role::Viewer,
        },
    );
    config.api_keys.insert(
        "rk_read".to_string(),
        ApiKeyConfig {
            name: "reader".to_string(),
            permissions: vec!["calls:read".to_string()],
            rate_limit: None,
        },
    );
    config
}

struct TestServer {
    addr: SocketAddr,
    sfu: Arc<WebRtcSfu>,
    handle: tokio::task::JoinHandle<()>,
    _outbound: mpsc::UnboundedReceiver<pbx_sip::Outbound>,
}

async fn start_server() -> TestServer {
    let (registry, _events) = Registry::new();
    let handler = Arc::new(SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ));
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
    let controller = Arc::new(CallController::new(handler, outbound_tx));
    let (mut sfu, _sfu_events) = WebRtcSfu::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
        .await
        .expect("bind sfu");
    sfu.start();
    let sfu = Arc::new(sfu);
    let auth = Arc::new(AuthManager::new(auth_config()));
    let metrics = Arc::new(MetricsExporter::new(MetricsConfig::default()));
    let server = WsServer::with_controller(WsConfig::default(), controller)
        .with_auth(auth)
        .with_webrtc(sfu.clone())
        .with_metrics(metrics);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind console");
    let addr = listener.local_addr().expect("console addr");
    let handle = server.serve_listener(listener);
    TestServer {
        addr,
        sfu,
        handle,
        _outbound: outbound_rx,
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client")
}

async fn login(client: &reqwest::Client, base: &str, username: &str, password: &str) -> String {
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({ "username": username, "password": password }))
        .send()
        .await
        .expect("login request");
    assert_eq!(response.status(), 200, "login for {username}");
    let body: Value = response.json().await.expect("login json");
    body["token"].as_str().expect("token").to_string()
}

#[tokio::test]
async fn console_is_served_and_login_enforces_credentials() {
    let server = start_server().await;
    let base = format!("http://{}", server.addr);
    let client = client();

    let html = client
        .get(format!("{base}/"))
        .send()
        .await
        .expect("console html");
    assert_eq!(html.status(), 200);
    let body = html.text().await.expect("html body");
    assert!(body.contains("Rusterisk <span>Console</span>"));
    assert!(body.contains("WebRTC phone"));
    assert!(body.contains("/api/v1/webrtc/offer"));
    assert!(body.contains("login-form"));

    let health = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), 200);

    let bad = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({ "username": "admin", "password": "wrong" }))
        .send()
        .await
        .expect("bad login");
    assert_eq!(bad.status(), 401);

    let token = login(&client, &base, "admin", "admin-pass").await;
    let me = client
        .get(format!("{base}/api/v1/auth/me"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("me");
    assert_eq!(me.status(), 200);
    let me_body: Value = me.json().await.expect("me json");
    assert_eq!(me_body["authenticated"], true);
    assert_eq!(me_body["username"], "admin");
    assert_eq!(me_body["role"], "admin");
    assert_eq!(me_body["permissions"][0], "*");

    let anonymous = client
        .get(format!("{base}/api/v1/calls"))
        .send()
        .await
        .expect("anonymous calls");
    assert_eq!(anonymous.status(), 401);

    server.handle.abort();
}

#[tokio::test]
async fn rbac_enforces_read_write_permissions_rest_and_api_key() {
    let server = start_server().await;
    let base = format!("http://{}", server.addr);
    let client = client();
    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let agent = login(&client, &base, "agent", "agent-pass").await;
    let admin = login(&client, &base, "admin", "admin-pass").await;

    let read = client
        .get(format!("{base}/api/v1/calls"))
        .bearer_auth(&viewer)
        .send()
        .await
        .expect("viewer read");
    assert_eq!(read.status(), 200);

    let viewer_write = client
        .post(format!("{base}/api/v1/calls"))
        .bearer_auth(&viewer)
        .json(&json!({ "from": "alice", "to": "bob" }))
        .send()
        .await
        .expect("viewer write");
    assert_eq!(viewer_write.status(), 403);
    let body: Value = viewer_write.json().await.expect("forbidden json");
    assert_eq!(body["permission"], "calls:write");

    let viewer_config = client
        .get(format!("{base}/api/v1/config"))
        .bearer_auth(&viewer)
        .send()
        .await
        .expect("viewer config");
    assert_eq!(viewer_config.status(), 403);

    let admin_config = client
        .get(format!("{base}/api/v1/config"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("admin config");
    assert_eq!(admin_config.status(), 200);
    let metrics = client
        .get(format!("{base}/metrics"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("metrics");
    assert_eq!(metrics.status(), 200);
    let metrics_body = metrics.text().await.expect("metrics body");
    assert!(
        metrics_body.contains("rusterisk_http_requests_total"),
        "http request counter missing:\n{metrics_body}"
    );
    assert!(metrics_body.contains("/api/v1/calls"));
    let viewer_metrics = client
        .get(format!("{base}/metrics"))
        .bearer_auth(&viewer)
        .send()
        .await
        .expect("viewer metrics");
    assert_eq!(viewer_metrics.status(), 403);

    let agent_write = client
        .post(format!("{base}/api/v1/calls"))
        .bearer_auth(&agent)
        .json(&json!({ "from": "alice", "to": "bob" }))
        .send()
        .await
        .expect("agent write");
    assert_eq!(
        agent_write.status(),
        400,
        "agent passes RBAC and reaches originate (no such endpoint)"
    );
    let agent_body: Value = agent_write.json().await.expect("agent json");
    assert_eq!(agent_body["ok"], false);

    let api_key_read = client
        .get(format!("{base}/api/v1/calls"))
        .header("x-api-key", "rk_read")
        .send()
        .await
        .expect("api key read");
    assert_eq!(api_key_read.status(), 200);
    let api_key_write = client
        .post(format!("{base}/api/v1/calls"))
        .header("x-api-key", "rk_read")
        .json(&json!({ "from": "alice", "to": "bob" }))
        .send()
        .await
        .expect("api key write");
    assert_eq!(api_key_write.status(), 403);

    server.handle.abort();
}

#[tokio::test]
async fn ws_control_requires_token_and_write_permission() {
    let server = start_server().await;
    let base = format!("http://{}", server.addr);
    let client = client();
    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let agent = login(&client, &base, "agent", "agent-pass").await;

    assert!(
        connect_async(format!("ws://{}/ws", server.addr))
            .await
            .is_err(),
        "ws without token is rejected"
    );
    assert!(
        connect_async(format!("ws://{}/ws?token={viewer}", server.addr))
            .await
            .is_err(),
        "viewer lacks calls:write for ws control"
    );

    let (mut socket, _) = connect_async(format!("ws://{}/ws?token={agent}", server.addr))
        .await
        .expect("agent websocket connects");
    socket
        .send(WsMessage::Text(
            json!({ "command": "originate", "from": "alice", "to": "bob" }).to_string(),
        ))
        .await
        .expect("send command");
    let message = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("ws response timeout")
        .expect("ws ended")
        .expect("ws read");
    let text = match message {
        WsMessage::Text(text) => text,
        other => panic!("unexpected ws message: {other:?}"),
    };
    let response: Value = serde_json::from_str(&text).expect("response json");
    assert_eq!(response["ok"], false);
    assert!(response["error"]
        .as_str()
        .is_some_and(|error| !error.is_empty()));

    server.handle.abort();
}

#[tokio::test]
async fn webrtc_offer_signaling_requires_permission_and_negotiates_answer() {
    let server = start_server().await;
    let base = format!("http://{}", server.addr);
    let client = client();
    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let agent = login(&client, &base, "agent", "agent-pass").await;

    let mut offerer = Str0mConfig::new().build(Instant::now());
    let mut sdp_api = offerer.sdp_api();
    sdp_api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
    let Some((offer, pending)) = sdp_api.apply() else {
        panic!("offerer generates an offer");
    };
    let offer_sdp = offer.to_sdp_string();

    let anonymous = client
        .post(format!("{base}/api/v1/webrtc/offer"))
        .json(&json!({ "sdp": offer_sdp }))
        .send()
        .await
        .expect("anonymous offer");
    assert_eq!(anonymous.status(), 401);

    let viewer_offer = client
        .post(format!("{base}/api/v1/webrtc/offer"))
        .bearer_auth(&viewer)
        .json(&json!({ "sdp": offer_sdp }))
        .send()
        .await
        .expect("viewer offer");
    assert_eq!(viewer_offer.status(), 403);
    let body: Value = viewer_offer.json().await.expect("forbidden json");
    assert_eq!(body["permission"], "phone:use");

    let response = client
        .post(format!("{base}/api/v1/webrtc/offer"))
        .bearer_auth(&agent)
        .json(&json!({ "sdp": offer_sdp }))
        .send()
        .await
        .expect("agent offer");
    assert_eq!(response.status(), 200);
    let answer: Value = response.json().await.expect("offer json");
    assert_eq!(answer["type"], "answer");
    let peer_id = answer["peer_id"].as_str().expect("peer id").to_string();
    let answer_sdp = answer["sdp"].as_str().expect("answer sdp");
    assert!(answer_sdp.contains("v=0"));
    assert!(answer_sdp.contains("m=audio"));
    assert!(server.sfu.get_ssrc(&peer_id).is_some(), "sfu tracks peer");

    let parsed = SdpAnswer::from_sdp_string(answer_sdp).expect("answer parses");
    offerer
        .sdp_api()
        .accept_answer(pending, parsed)
        .expect("offerer accepts server answer");

    let invalid = client
        .post(format!("{base}/api/v1/webrtc/offer"))
        .bearer_auth(&agent)
        .json(&json!({ "sdp": "not an sdp" }))
        .send()
        .await
        .expect("invalid offer");
    assert_eq!(invalid.status(), 400);

    let close = client
        .delete(format!("{base}/api/v1/webrtc/{peer_id}"))
        .bearer_auth(&agent)
        .send()
        .await
        .expect("close offer");
    assert_eq!(close.status(), 200);
    assert!(
        server.sfu.get_ssrc(&peer_id).is_none(),
        "peer removed after close"
    );

    server.handle.abort();
}
