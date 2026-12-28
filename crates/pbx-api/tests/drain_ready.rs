use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use pbx_api::{
    ApiKeyConfig, AuthConfig, AuthManager, CallController, Role, UserConfig, WsConfig, WsServer,
};
use pbx_core::registry::Registry;
use pbx_sip::{DrainController, SipHandler};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "drain-test-secret".to_string();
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
        "viewer".to_string(),
        UserConfig {
            username: "viewer".to_string(),
            password: "view-pass".to_string(),
            name: "Viewer".to_string(),
            role: Role::Viewer,
        },
    );
    config.api_keys.insert(
        "rk_admin".to_string(),
        ApiKeyConfig {
            name: "admin-key".to_string(),
            permissions: vec!["config:write".to_string()],
            rate_limit: None,
        },
    );
    config
}

async fn start_server(drain: Option<DrainController>) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let (registry, _events) = Registry::new();
    let handler = Arc::new(SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ));
    let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
    let controller = Arc::new(CallController::new(handler, outbound_tx));
    let auth = Arc::new(AuthManager::new(auth_config()));
    let mut server = WsServer::with_controller(WsConfig::default(), controller).with_auth(auth);
    if let Some(drain) = drain {
        server = server.with_drain(drain);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind console");
    let addr = listener.local_addr().expect("console addr");
    (addr, server.serve_listener(listener))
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
async fn drain_endpoint_requires_permission_and_flips_readiness() {
    let drain = DrainController::new();
    let (addr, handle) = start_server(Some(drain.clone())).await;
    let base = format!("http://{addr}");
    let client = client();

    let ready = client
        .get(format!("{base}/ready"))
        .send()
        .await
        .expect("ready");
    assert_eq!(ready.status(), 200);
    let body: Value = ready.json().await.expect("ready body");
    assert_eq!(body["status"], "ready");

    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let forbidden = client
        .post(format!("{base}/api/v1/admin/drain"))
        .bearer_auth(&viewer)
        .send()
        .await
        .expect("viewer drain");
    assert_eq!(forbidden.status(), 403);
    assert!(!drain.is_draining());

    let admin = login(&client, &base, "admin", "admin-pass").await;
    let triggered = client
        .post(format!("{base}/api/v1/admin/drain"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("admin drain");
    assert_eq!(triggered.status(), 200);
    let body: Value = triggered.json().await.expect("drain body");
    assert_eq!(body["draining"], true);
    assert_eq!(body["newly_triggered"], true);
    assert!(drain.is_draining());

    let ready = client
        .get(format!("{base}/ready"))
        .send()
        .await
        .expect("ready");
    assert_eq!(ready.status(), 503);
    let body: Value = ready.json().await.expect("draining body");
    assert_eq!(body["status"], "draining");

    let health = client
        .get(format!("{base}/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), 200);

    let again = client
        .post(format!("{base}/api/v1/admin/drain"))
        .header("x-api-key", "rk_admin")
        .send()
        .await
        .expect("api key drain");
    assert_eq!(again.status(), 200);
    let body: Value = again.json().await.expect("drain body");
    assert_eq!(body["newly_triggered"], false);

    handle.abort();
}

#[tokio::test]
async fn drain_endpoint_without_controller_returns_503() {
    let (addr, handle) = start_server(None).await;
    let base = format!("http://{addr}");
    let client = client();

    let admin = login(&client, &base, "admin", "admin-pass").await;
    let response = client
        .post(format!("{base}/api/v1/admin/drain"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("drain without controller");
    assert_eq!(response.status(), 503);
    let ready = client
        .get(format!("{base}/ready"))
        .send()
        .await
        .expect("ready");
    assert_eq!(ready.status(), 200);
    handle.abort();
}
