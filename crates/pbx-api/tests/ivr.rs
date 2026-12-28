use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use pbx_api::{AuthConfig, AuthManager, CallController, Role, UserConfig, WsConfig, WsServer};
use pbx_core::registry::Registry;
use pbx_sip::{ivr::IvrStore, SipHandler};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use uuid::Uuid;

struct IvrFiles(PathBuf);

impl IvrFiles {
    fn new() -> Self {
        let files = Self(std::env::temp_dir().join(format!("rusterisk-ivr-{}", Uuid::new_v4())));
        std::fs::create_dir(&files.0).expect("create IVR sound directory");
        for name in ["welcome.wav", "draft.wav", "sales.wav", "operator.wav"] {
            let spec = hound::WavSpec {
                channels: 1,
                sample_rate: 8_000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            };
            let mut writer =
                hound::WavWriter::create(files.0.join(name), spec).expect("wav writer");
            for _ in 0..640 {
                writer.write_sample(0i16).expect("write wav sample");
            }
            writer.finalize().expect("finalize wav");
        }
        files
    }

    fn open(&self) -> Arc<IvrStore> {
        Arc::new(IvrStore::open(self.0.join("ivr.json"), &self.0).expect("open IVR store"))
    }
}

impl Drop for IvrFiles {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "ivr-integration-test-secret".to_string();
    config.jwt_expiry_secs = 3600;
    for (username, password, name, role) in [
        ("admin", "admin-pass", "Administrator", Role::Admin),
        ("viewer", "view-pass", "Viewer", Role::Viewer),
    ] {
        config.users.insert(
            username.to_string(),
            UserConfig {
                username: username.to_string(),
                password: password.to_string(),
                name: name.to_string(),
                role,
            },
        );
    }
    config
}

async fn start_server(store: Option<Arc<IvrStore>>, with_auth: bool) -> (String, JoinHandle<()>) {
    let (registry, _events) = Registry::new();
    let handler = Arc::new(SipHandler::new(
        registry,
        SocketAddr::from(([127, 0, 0, 1], 5060)),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    ));
    let (outbound_tx, _outbound_rx) = mpsc::unbounded_channel();
    let controller = Arc::new(CallController::new(handler, outbound_tx));
    let mut server = WsServer::with_controller(WsConfig::default(), controller);
    if with_auth {
        server = server.with_auth(Arc::new(AuthManager::new(auth_config())));
    }
    if let Some(store) = store {
        server = server.with_ivr(store);
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind console");
    let addr = listener.local_addr().expect("console addr");
    (format!("http://{addr}"), server.serve_listener(listener))
}

fn client() -> Client {
    Client::builder().no_proxy().build().expect("http client")
}

async fn expect_status(request: RequestBuilder, expected: u16) -> Response {
    let response = request.send().await.expect("send request");
    let status = response.status().as_u16();
    if status != expected {
        let url = response.url().clone();
        let body = response.text().await.expect("error response body");
        panic!("{url}: expected {expected}, got {status}: {body}");
    }
    response
}

async fn ok_json(request: RequestBuilder) -> Value {
    expect_status(request, 200)
        .await
        .json()
        .await
        .expect("response JSON")
}

async fn login(client: &Client, base: &str, username: &str, password: &str) -> String {
    let body = ok_json(
        client
            .post(format!("{base}/api/v1/auth/login"))
            .json(&json!({ "username": username, "password": password })),
    )
    .await;
    body["token"].as_str().expect("login token").to_string()
}

fn menu(greeting: &str) -> Value {
    json!({
        "context": "default",
        "extension": "700",
        "greeting": greeting,
        "choices": [
            { "digit": "1", "prompt": "sales.wav" },
            { "digit": "#", "prompt": "operator.wav" }
        ]
    })
}

fn active_id(snapshot: &Value) -> u64 {
    snapshot["active"]["id"]
        .as_u64()
        .expect("active version ID")
}

#[tokio::test]
async fn ivr_publish_simulate_rollback_and_reopen() {
    let files = IvrFiles::new();
    let (base, server) = start_server(Some(files.open()), true).await;
    let client = client();
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let url = format!("{base}/api/v1/ivr");
    let get = || client.get(&url).bearer_auth(&admin);
    let publish = |base_version: Option<u64>, menu: &Value| {
        client.put(&url).bearer_auth(&admin).json(&json!({
            "base_version": base_version, "menu": menu
        }))
    };
    let rollback = |base_version, version| {
        client
            .post(format!("{url}/rollback"))
            .bearer_auth(&admin)
            .json(&json!({
                "base_version": base_version, "version": version
            }))
    };

    assert_eq!(
        ok_json(get()).await,
        json!({ "versions": [], "active": null })
    );

    let first_menu = menu("welcome.wav");
    let first = ok_json(publish(None, &first_menu)).await;
    let first_id = active_id(&first);
    assert_eq!(first["active"]["menu"], first_menu);
    let versions = first["versions"].as_array().expect("version list");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0]["id"], first_id);
    assert_eq!(versions[0].get("restored_from"), Some(&Value::Null));
    for field in ["created_at", "published_by"] {
        assert!(
            versions[0][field]
                .as_str()
                .is_some_and(|text| !text.is_empty()),
            "{field}"
        );
    }

    let draft = menu("draft.wav");
    for (digit, prompt) in [
        (Some("#"), Some("operator.wav")),
        (Some("0"), None),
        (None, None),
    ] {
        let simulation = ok_json(
            client
                .post(format!("{url}/simulate"))
                .bearer_auth(&admin)
                .json(&json!({
                    "menu": draft, "digit": digit
                })),
        )
        .await;
        assert_eq!(
            simulation,
            json!({ "greeting": "draft.wav", "digit": digit, "prompt": prompt })
        );
    }
    assert_eq!(ok_json(get()).await, first);

    let second = ok_json(publish(Some(first_id), &draft)).await;
    let second_id = active_id(&second);
    assert!(second_id > first_id);
    assert_eq!(second["active"]["menu"], draft);

    expect_status(publish(Some(first_id), &first_menu), 409).await;
    expect_status(rollback(first_id, first_id), 409).await;
    expect_status(rollback(second_id, second_id + 1), 404).await;
    assert_eq!(ok_json(get()).await, second);

    let restored = ok_json(rollback(second_id, first_id)).await;
    let restored_id = active_id(&restored);
    assert!(restored_id > second_id);
    assert_eq!(restored["active"]["menu"], first_menu);
    assert_eq!(restored["versions"][0]["restored_from"], first_id);
    let ids: Vec<_> = restored["versions"]
        .as_array()
        .expect("version list")
        .iter()
        .map(|version| version["id"].as_u64().expect("history version ID"))
        .collect();
    assert_eq!(ids, [restored_id, second_id, first_id]);
    assert_eq!(ok_json(get()).await, restored);

    server.abort();
    let _ = server.await;
    let (base, reopened) = start_server(Some(files.open()), true).await;
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let persisted = ok_json(client.get(format!("{base}/api/v1/ivr")).bearer_auth(admin)).await;
    assert_eq!(persisted, restored);
    reopened.abort();
}

#[tokio::test]
async fn ivr_rejects_invalid_menu_and_simulation_without_publishing() {
    let files = IvrFiles::new();
    let (base, server) = start_server(Some(files.open()), true).await;
    let client = client();
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let url = format!("{base}/api/v1/ivr");

    let mut invalid_digit = menu("welcome.wav");
    invalid_digit["choices"][0]["digit"] = json!("A");
    let mut duplicate_digit = menu("welcome.wav");
    duplicate_digit["choices"][1]["digit"] = json!("1");
    for invalid in [invalid_digit, duplicate_digit, menu("missing.wav")] {
        expect_status(
            client.put(&url).bearer_auth(&admin).json(&json!({
                "base_version": null, "menu": invalid
            })),
            422,
        )
        .await;
    }
    expect_status(
        client
            .post(format!("{url}/simulate"))
            .bearer_auth(&admin)
            .json(&json!({
                "menu": menu("welcome.wav"), "digit": "A"
            })),
        422,
    )
    .await;
    let snapshot = ok_json(client.get(&url).bearer_auth(&admin)).await;
    assert_eq!(snapshot, json!({ "versions": [], "active": null }));
    server.abort();
}

async fn expect_ivr_status(client: &Client, base: &str, token: Option<&str>, expected: u16) {
    for (method, suffix, body) in [
        (Method::GET, "", None),
        (
            Method::PUT,
            "",
            Some(json!({ "base_version": null, "menu": menu("welcome.wav") })),
        ),
        (
            Method::POST,
            "/simulate",
            Some(json!({ "menu": menu("welcome.wav"), "digit": null })),
        ),
        (
            Method::POST,
            "/rollback",
            Some(json!({ "base_version": null, "version": 1 })),
        ),
    ] {
        let mut request = client.request(method, format!("{base}/api/v1/ivr{suffix}"));
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        expect_status(request, expected).await;
    }
}

#[tokio::test]
async fn ivr_requires_auth_and_reports_unconfigured_store() {
    let files = IvrFiles::new();
    let client = client();
    let (base, server) = start_server(Some(files.open()), true).await;
    expect_ivr_status(&client, &base, None, 401).await;
    let viewer = login(&client, &base, "viewer", "view-pass").await;
    expect_ivr_status(&client, &base, Some(&viewer), 403).await;
    server.abort();
    let _ = server.await;

    let (base, server) = start_server(Some(files.open()), false).await;
    expect_ivr_status(&client, &base, None, 401).await;
    server.abort();

    let (base, server) = start_server(None, true).await;
    let admin = login(&client, &base, "admin", "admin-pass").await;
    expect_ivr_status(&client, &base, Some(&admin), 503).await;
    server.abort();
}
