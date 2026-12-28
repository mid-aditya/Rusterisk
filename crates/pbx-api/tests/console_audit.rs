use std::sync::Arc;

use pbx_api::{AuditLog, AuthConfig, AuthManager, Role, UserConfig, WsConfig, WsServer};
use serde_json::{json, Value};
use tokio::net::TcpListener;

#[tokio::test]
async fn console_audit_records_outcomes_without_request_secrets() {
    let path = std::env::temp_dir().join(format!("rusterisk-audit-{}.jsonl", uuid::Uuid::new_v4()));
    let mut config = AuthConfig::default();
    config.jwt_secret = "audit-test-signing-secret".into();
    config.users.insert(
        "audit-viewer".into(),
        UserConfig {
            username: "audit-viewer".into(),
            password: "audit-test-password".into(),
            name: "Display name not logged".into(),
            role: Role::Viewer,
        },
    );
    let auth = Arc::new(AuthManager::new(config));
    let server = WsServer::new(WsConfig::default())
        .with_auth(auth.clone())
        .with_audit_log(Arc::new(AuditLog::open(&path).unwrap()));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let handle = server.serve_listener(listener);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();

    let login = format!("{base}/api/v1/auth/login");
    let failed = client
        .post(&login)
        .json(&json!({"username": "unverified-user", "password": "bad-password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 401);
    let signed_in: Value = client
        .post(&login)
        .json(&json!({"username": "audit-viewer", "password": "audit-test-password"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let viewer = signed_in["token"].as_str().unwrap();
    let endpoint = format!("{base}/api/v1/config?tag=private-query");
    let request_body = json!({"test": "private-request-body"});
    let anonymous = client
        .put(&endpoint)
        .json(&request_body)
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    let forbidden = client
        .put(&endpoint)
        .bearer_auth(viewer)
        .json(&request_body)
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);
    let admin = auth
        .create_role_token("audit-admin", "Admin", Role::Admin)
        .unwrap();
    let allowed = client
        .put(&endpoint)
        .bearer_auth(&admin)
        .json(&request_body)
        .send()
        .await
        .unwrap();
    assert_eq!(allowed.status(), 200);

    let log = std::fs::read_to_string(&path).unwrap();
    let records: Vec<Value> = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), 5);
    for (record, (action, status, actor, method, route)) in records.iter().zip([
        ("login", 401, None, "POST", "/api/v1/auth/login"),
        (
            "login",
            200,
            Some("audit-viewer"),
            "POST",
            "/api/v1/auth/login",
        ),
        ("access_denied", 401, None, "PUT", "/api/v1/config"),
        (
            "access_denied",
            403,
            Some("audit-viewer"),
            "PUT",
            "/api/v1/config",
        ),
        (
            "rest_write",
            200,
            Some("audit-admin"),
            "PUT",
            "/api/v1/config",
        ),
    ]) {
        assert_eq!(record["action"], action);
        assert_eq!(record["status"], status);
        assert_eq!(record["actor"], json!(actor));
        assert_eq!(record["method"], method);
        assert_eq!(record["route"], route);
        assert!(
            chrono::DateTime::parse_from_rfc3339(record["occurred_at"].as_str().unwrap()).is_ok()
        );
    }
    for secret in [
        viewer,
        &admin,
        "unverified-user",
        "bad-password",
        "audit-test-password",
        "Display name not logged",
        "private-query",
        "private-request-body",
    ] {
        assert!(!log.contains(secret));
    }
    drop(server);
    handle.abort();
    let _ = handle.await;
    let reopened = AuditLog::open(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), log);
    drop(reopened);
    std::fs::remove_file(&path).unwrap();
}
