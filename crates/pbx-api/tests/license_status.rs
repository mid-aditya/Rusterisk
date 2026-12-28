use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use pbx_api::{AuthConfig, AuthManager, CallController, Role, UserConfig, WsConfig, WsServer};
use pbx_core::registry::Registry;
use pbx_license::{LicenseClaims, LicenseKeypair, LicenseManager, LicensePolicy};
use pbx_sip::SipHandler;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "license-test-secret".to_string();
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
    config
}

fn licensed_manager() -> Arc<LicenseManager> {
    let keypair = LicenseKeypair::generate().expect("keypair");
    let mut claims = LicenseClaims::new("lic-1", "Acme", 1_700_000_000, None);
    claims.edition = "pro".to_string();
    claims.features = vec!["ai".to_string(), "call_recording".to_string()];
    claims.limits.max_concurrent_calls = Some(50);
    claims.limits.max_endpoints = Some(100);
    let token = keypair.sign(&claims).expect("sign");
    Arc::new(LicenseManager::new(LicensePolicy {
        public_key: Some(keypair.public_key_hex()),
        token: Some(token),
        trial_days: 30,
        grace_days: 7,
        enforce: true,
    }))
}

async fn start_server(
    license: Option<Arc<LicenseManager>>,
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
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
    if let Some(license) = license {
        server = server.with_license(license);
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
async fn license_endpoint_reports_signed_claims_and_enforces_config_read() {
    let (addr, handle) = start_server(Some(licensed_manager())).await;
    let base = format!("http://{addr}");
    let client = client();

    let anonymous = client
        .get(format!("{base}/api/v1/license"))
        .send()
        .await
        .expect("anonymous license");
    assert_eq!(anonymous.status(), 401);

    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let forbidden = client
        .get(format!("{base}/api/v1/license"))
        .bearer_auth(&viewer)
        .send()
        .await
        .expect("viewer license");
    assert_eq!(forbidden.status(), 403);

    let admin = login(&client, &base, "admin", "admin-pass").await;
    let response = client
        .get(format!("{base}/api/v1/license"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("admin license");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("license json");
    assert_eq!(body["status"], "licensed");
    assert_eq!(body["edition"], "pro");
    assert_eq!(body["customer"], "Acme");
    assert_eq!(body["license_id"], "lic-1");
    assert_eq!(body["features"], json!(["ai", "call_recording"]));
    assert_eq!(body["limits"]["max_concurrent_calls"], 50);
    assert_eq!(body["limits"]["max_endpoints"], 100);
    assert_eq!(body["enforce"], true);
    assert!(body["expires_at"].is_null());

    handle.abort();
}

#[tokio::test]
async fn license_endpoint_reports_trial_and_503_when_not_configured() {
    let trial = Arc::new(LicenseManager::new(LicensePolicy {
        trial_days: 30,
        grace_days: 7,
        ..LicensePolicy::default()
    }));
    let (addr, handle) = start_server(Some(trial)).await;
    let base = format!("http://{addr}");
    let client = client();
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let response = client
        .get(format!("{base}/api/v1/license"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("trial license");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("trial json");
    assert_eq!(body["status"], "trial");
    assert_eq!(body["edition"], "trial");
    assert_eq!(body["days_remaining"], 30);
    handle.abort();

    let (addr, handle) = start_server(None).await;
    let base = format!("http://{addr}");
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let response = client
        .get(format!("{base}/api/v1/license"))
        .bearer_auth(&admin)
        .send()
        .await
        .expect("unconfigured license");
    assert_eq!(response.status(), 503);
    handle.abort();
}
