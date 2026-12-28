use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use pbx_api::{AuthConfig, AuthManager, CallController, Role, UserConfig, WsConfig, WsServer};
use pbx_core::registry::Registry;
use pbx_sip::SipHandler;
use pbx_voicemail::store::encode_wav;
use pbx_voicemail::{Mailbox, VoicemailStore};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{json, Value};
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use uuid::Uuid;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("rusterisk-voicemail-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn open_store(&self) -> Arc<VoicemailStore> {
        Arc::new(VoicemailStore::open(self.0.join("vm")).expect("open voicemail store"))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "voicemail-integration-test-secret".to_string();
    config.jwt_expiry_secs = 3600;
    for (username, password, name, role) in [
        ("admin", "admin-pass", "Administrator", Role::Admin),
        ("agent", "agent-pass", "Agent", Role::Agent),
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

async fn start_server(
    store: Option<Arc<VoicemailStore>>,
    with_auth: bool,
) -> (String, JoinHandle<()>) {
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
        server = server.with_voicemail(store);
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

#[tokio::test]
async fn voicemail_console_crud_operations_and_rbac() {
    let files = TempDir::new();
    let store = files.open_store();
    let (base, server) = start_server(Some(store.clone()), true).await;
    let client = client();
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let agent = login(&client, &base, "agent", "agent-pass").await;
    let viewer = login(&client, &base, "viewer", "view-pass").await;
    let mailboxes_url = format!("{base}/api/v1/voicemail/mailboxes");

    // Unauthenticated requests are rejected and viewers are read-only.
    expect_status(client.get(&mailboxes_url), 401).await;
    let listed = ok_json(client.get(&mailboxes_url).bearer_auth(&viewer)).await;
    assert_eq!(listed, json!({ "mailboxes": [] }));
    expect_status(
        client
            .post(&mailboxes_url)
            .bearer_auth(&viewer)
            .json(&json!({ "id": "1000", "name": "Alice" })),
        403,
    )
    .await;

    // Agents may create mailboxes; admins have full access.
    let created = expect_status(
        client
            .post(&mailboxes_url)
            .bearer_auth(&agent)
            .json(&json!({ "id": "1000", "name": "Alice", "email": "alice@example.test" })),
        201,
    )
    .await
    .json::<Value>()
    .await
    .expect("created mailbox");
    assert_eq!(created["id"], "1000");
    assert_eq!(created["name"], "Alice");
    assert_eq!(created["email"], "alice@example.test");
    expect_status(
        client
            .post(&mailboxes_url)
            .bearer_auth(&admin)
            .json(&json!({ "id": "../bad", "name": "Bad" })),
        400,
    )
    .await;
    expect_status(
        client
            .post(&mailboxes_url)
            .bearer_auth(&admin)
            .json(&json!({ "id": "1000", "name": "Duplicate" })),
        400,
    )
    .await;
    expect_status(
        client
            .post(&mailboxes_url)
            .bearer_auth(&admin)
            .json(&json!({ "id": "2000", "name": "Bob" })),
        201,
    )
    .await;

    // Greeting upload, fetch and clear.
    let greeting_url = format!("{mailboxes_url}/1000/greeting");
    expect_status(client.get(&greeting_url).bearer_auth(&viewer), 404).await;
    let wav = encode_wav(&[500i16; 800]).expect("wav");
    let updated = ok_json(
        client
            .put(&greeting_url)
            .bearer_auth(&admin)
            .json(&json!({ "wav_base64": BASE64.encode(&wav) })),
    )
    .await;
    assert!(updated["mailbox"]["greeting"].as_str().is_some());
    let fetched = expect_status(client.get(&greeting_url).bearer_auth(&viewer), 200).await;
    assert_eq!(
        fetched
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/wav")
    );
    assert_eq!(
        fetched.bytes().await.expect("greeting bytes").as_ref(),
        wav.as_slice()
    );
    let cleared = ok_json(client.delete(&greeting_url).bearer_auth(&admin)).await;
    assert!(cleared["mailbox"]["greeting"].is_null());
    expect_status(client.get(&greeting_url).bearer_auth(&admin), 404).await;

    // Seed messages through the store and exercise message operations.
    let first = store
        .save_message_from_samples("1000", "alice", Some("Alice"), &[900i16; 1600])
        .expect("first message");
    let second = store
        .save_message_from_samples("1000", "carol", None, &[600i16; 800])
        .expect("second message");
    let mwi = ok_json(
        client
            .get(format!("{mailboxes_url}/1000/mwi"))
            .bearer_auth(&viewer),
    )
    .await;
    assert_eq!(mwi["new_messages"], 2);
    assert_eq!(mwi["saved_messages"], 0);
    assert_eq!(mwi["waiting"], true);
    assert!(mwi["body"]
        .as_str()
        .expect("mwi body")
        .contains("Voice-Message: 2/0 (0/0)"));

    let list_url = format!("{base}/api/v1/voicemail/mailboxes/1000/messages");
    let listed = ok_json(client.get(&list_url).bearer_auth(&viewer)).await;
    assert_eq!(listed["messages"].as_array().expect("list").len(), 2);

    let message_url = format!("{list_url}/{}", first.id);
    expect_status(client.get(&message_url).bearer_auth(&viewer), 200).await;
    let recording = expect_status(
        client
            .get(format!("{message_url}/recording"))
            .bearer_auth(&viewer),
        200,
    )
    .await;
    assert!(recording
        .bytes()
        .await
        .expect("recording")
        .starts_with(b"RIFF"));

    let played = ok_json(
        client
            .post(format!("{message_url}/play"))
            .bearer_auth(&agent),
    )
    .await;
    assert_eq!(played["message"]["heard"], true);
    let saved = ok_json(
        client
            .post(format!("{message_url}/save"))
            .bearer_auth(&agent),
    )
    .await;
    assert_eq!(saved["message"]["saved"], true);
    assert_eq!(saved["mwi"]["new_messages"], 1);
    assert_eq!(saved["mwi"]["saved_messages"], 1);
    assert_eq!(saved["mwi"]["waiting"], true);

    expect_status(
        client
            .post(format!("{message_url}/play"))
            .bearer_auth(&viewer),
        403,
    )
    .await;
    expect_status(
        client
            .get(format!("{list_url}/{}", Uuid::new_v4()))
            .bearer_auth(&viewer),
        404,
    )
    .await;
    expect_status(
        client
            .get(format!("{list_url}/not-a-uuid"))
            .bearer_auth(&viewer),
        400,
    )
    .await;

    let forwarded = expect_status(
        client
            .post(format!("{message_url}/forward"))
            .bearer_auth(&agent)
            .json(&json!({ "mailbox": "2000" })),
        201,
    )
    .await
    .json::<Value>()
    .await
    .expect("forwarded message");
    assert_eq!(forwarded["mailbox"], "2000");
    assert_eq!(forwarded["forwarded_from"], first.id.to_string());
    let bob_messages = ok_json(
        client
            .get(format!("{base}/api/v1/voicemail/mailboxes/2000/messages"))
            .bearer_auth(&viewer),
    )
    .await;
    assert_eq!(bob_messages["messages"].as_array().expect("bob").len(), 1);

    let reply = expect_status(
        client
            .post(format!("{message_url}/reply"))
            .bearer_auth(&agent)
            .json(&json!({
                "transcript": "Thanks for calling",
                "wav_base64": BASE64.encode(&wav)
            })),
        201,
    )
    .await
    .json::<Value>()
    .await
    .expect("reply message");
    assert_eq!(reply["reply_to"], first.id.to_string());
    assert_eq!(reply["transcript"], "Thanks for calling");
    assert_eq!(reply["saved"], true);
    assert_eq!(reply["mailbox"], "1000");

    // Soft delete hides the message; permanent delete removes its recording.
    let deleted = ok_json(
        client
            .delete(format!("{list_url}/{}", second.id))
            .bearer_auth(&admin),
    )
    .await;
    assert_eq!(deleted["message"]["deleted"], true);
    let visible = ok_json(client.get(&list_url).bearer_auth(&viewer)).await;
    assert!(visible["messages"]
        .as_array()
        .expect("visible messages")
        .iter()
        .all(|message| message["id"] != second.id.to_string()));
    let with_deleted = ok_json(
        client
            .get(format!("{list_url}?include_deleted=true"))
            .bearer_auth(&viewer),
    )
    .await;
    assert_eq!(with_deleted["messages"].as_array().expect("all").len(), 3);
    expect_status(
        client
            .delete(format!("{message_url}?permanent=true"))
            .bearer_auth(&admin),
        200,
    )
    .await;
    expect_status(
        client
            .get(format!("{message_url}/recording"))
            .bearer_auth(&admin),
        404,
    )
    .await;

    // Remove the greeting and make sure listing reflects stored mailboxes.
    let mailboxes = ok_json(client.get(&mailboxes_url).bearer_auth(&viewer)).await;
    assert_eq!(
        mailboxes["mailboxes"].as_array().expect("mailboxes").len(),
        2
    );

    server.abort();
}

#[tokio::test]
async fn voicemail_endpoints_return_503_when_not_configured() {
    let (base, server) = start_server(None, true).await;
    let client = client();
    let admin = login(&client, &base, "admin", "admin-pass").await;
    let response = expect_status(
        client
            .get(format!("{base}/api/v1/voicemail/mailboxes"))
            .bearer_auth(&admin),
        503,
    )
    .await;
    let body: Value = response.json().await.expect("error JSON");
    assert!(body["error"].as_str().is_some_and(|text| !text.is_empty()));
    server.abort();
}

#[tokio::test]
async fn voicemail_store_is_accessible_without_auth_when_unconfigured() {
    let files = TempDir::new();
    let store = files.open_store();
    store
        .create_mailbox(Mailbox::new("1000", "Alice"))
        .expect("mailbox");
    let (base, server) = start_server(Some(store), false).await;
    let client = client();
    let listed = ok_json(client.get(format!("{base}/api/v1/voicemail/mailboxes"))).await;
    assert_eq!(listed["mailboxes"][0]["id"], "1000");
    server.abort();
}
