use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::StreamExt;
use pbx_acd::{call_uuid, Store, TranscriptRecord};
use pbx_api::{
    ApiKeyConfig, AuthConfig, AuthManager, Role, UserConfig, WsConfig, WsEvent, WsServer,
};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use uuid::Uuid;

fn auth_config() -> AuthConfig {
    let mut config = AuthConfig::default();
    config.jwt_secret = "transcripts-test-secret".to_string();
    config.jwt_expiry_secs = 3600;
    config.users.insert(
        "viewer".to_string(),
        UserConfig {
            username: "viewer".to_string(),
            password: "view-pass".to_string(),
            name: "Viewer".to_string(),
            role: Role::Viewer,
        },
    );
    config.users.insert(
        "admin".to_string(),
        UserConfig {
            username: "admin".to_string(),
            password: "admin-pass".to_string(),
            name: "Administrator".to_string(),
            role: Role::Admin,
        },
    );
    config.api_keys.insert(
        "rk_calls".to_string(),
        ApiKeyConfig {
            name: "calls-only".to_string(),
            permissions: vec!["calls:read".to_string()],
            rate_limit: None,
        },
    );
    config
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("http client")
}

#[tokio::test]
async fn transcripts_api_filters_rbac_and_broadcasts_live_ws_event() {
    let store = Arc::new(
        Store::connect("sqlite::memory:")
            .await
            .expect("sqlite memory"),
    );
    store.migrate().await.expect("migrate");
    let call_id = call_uuid("call-api");
    store
        .save_transcript(&TranscriptRecord {
            id: Uuid::new_v4(),
            call_id,
            session_id: Some("session-1".to_string()),
            source: "live".to_string(),
            source_path: None,
            text: "hello live".to_string(),
            is_final: true,
            confidence: 0.9,
            created_at: SystemTime::now(),
        })
        .await
        .expect("save live");
    store
        .save_transcript(&TranscriptRecord {
            id: Uuid::new_v4(),
            call_id,
            session_id: None,
            source: "offline".to_string(),
            source_path: Some("recordings/call-api.wav".to_string()),
            text: "offline transcript".to_string(),
            is_final: true,
            confidence: 0.95,
            created_at: SystemTime::now(),
        })
        .await
        .expect("save offline");
    store
        .save_transcript(&TranscriptRecord {
            id: Uuid::new_v4(),
            call_id,
            session_id: Some("session-1".to_string()),
            source: "live".to_string(),
            source_path: None,
            text: "partial".to_string(),
            is_final: false,
            confidence: 0.4,
            created_at: SystemTime::now(),
        })
        .await
        .expect("save interim");

    let auth = Arc::new(AuthManager::new(auth_config()));
    let server = WsServer::new(WsConfig::default())
        .with_auth(auth)
        .with_store(store.clone());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind console");
    let addr: SocketAddr = listener.local_addr().expect("console addr");
    let _handle = server.serve_listener(listener);
    let base = format!("http://{addr}");
    let http = client();

    let login = http
        .post(format!("{base}/api/v1/auth/login"))
        .json(&serde_json::json!({ "username": "viewer", "password": "view-pass" }))
        .send()
        .await
        .expect("login request");
    assert_eq!(login.status(), 200);
    let body: Value = login.json().await.expect("login json");
    let token = body["token"].as_str().expect("token").to_string();

    let response = http
        .get(format!("{base}/api/v1/transcripts?call_id=call-api"))
        .bearer_auth(&token)
        .send()
        .await
        .expect("transcripts request");
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.expect("transcripts json");
    assert_eq!(body["storage_enabled"], true);
    let rows = body["transcripts"].as_array().expect("transcript array");
    assert_eq!(rows.len(), 3);
    assert!(rows
        .iter()
        .any(|row| row["source"] == "offline" && row["text"] == "offline transcript"));
    assert!(rows.iter().any(|row| row["source"] == "live"
        && row["session_id"] == "session-1"
        && row["text"] == "hello live"));
    assert!(rows
        .iter()
        .any(|row| row["text"] == "partial" && row["is_final"] == false));

    let final_only = http
        .get(format!(
            "{base}/api/v1/transcripts?call_id=call-api&final_only=true"
        ))
        .bearer_auth(&token)
        .send()
        .await
        .expect("final-only request");
    assert_eq!(final_only.status(), 200);
    let body: Value = final_only.json().await.expect("final-only json");
    assert_eq!(body["transcripts"].as_array().map(Vec::len), Some(2));
    assert!(body["transcripts"]
        .as_array()
        .expect("array")
        .iter()
        .all(|row| row["is_final"] == true));

    let denied = http
        .get(format!("{base}/api/v1/transcripts"))
        .header("x-api-key", "rk_calls")
        .send()
        .await
        .expect("denied request");
    assert_eq!(denied.status(), 403);

    let admin_login = http
        .post(format!("{base}/api/v1/auth/login"))
        .json(&serde_json::json!({ "username": "admin", "password": "admin-pass" }))
        .send()
        .await
        .expect("admin login request");
    assert_eq!(admin_login.status(), 200);
    let admin_body: Value = admin_login.json().await.expect("admin login json");
    let admin_token = admin_body["token"]
        .as_str()
        .expect("admin token")
        .to_string();
    let url = format!("ws://{addr}/ws?token={admin_token}");
    let (mut socket, _) = connect_async(url).await.expect("ws connect");
    server.broadcast_event(WsEvent::Transcript {
        call_id: "call-api".to_string(),
        session_id: "session-1".to_string(),
        text: "live segment".to_string(),
        is_final: true,
        confidence: 0.8,
    });
    let message = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("ws event timeout")
        .expect("ws stream closed")
        .expect("ws message");
    let text = message.into_text().expect("text frame");
    let event: Value = serde_json::from_str(&text).expect("ws json");
    assert_eq!(event["type"], "Transcript");
    assert_eq!(event["text"], "live segment");
    assert_eq!(event["call_id"], "call-api");
    assert_eq!(event["is_final"], true);
}
