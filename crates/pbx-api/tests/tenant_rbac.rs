use std::net::Ipv4Addr;
use std::sync::Arc;

use pbx_api::{
    ApiKeyConfig, AuthConfig, AuthManager, Role, Tenancy, TenancyConfig, TenantCdr, WsConfig,
    WsServer,
};
use reqwest::{Client, RequestBuilder};
use serde_json::{json, Value};
use tokio::{net::TcpListener, task::JoinHandle};

async fn serve(server: WsServer) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    (format!("http://{addr}"), server.serve_listener(listener))
}

async fn expect(request: RequestBuilder, status: u16) -> Value {
    let response = request.send().await.unwrap();
    let actual = response.status().as_u16();
    let url = response.url().clone();
    let body = response.text().await.unwrap();
    assert_eq!(actual, status, "{}: {body}", url.path());
    serde_json::from_str(&body).unwrap()
}

#[tokio::test]
async fn tenant_memberships_scope_existing_sessions_and_never_grant_global_access() {
    let mut config = AuthConfig::default();
    config.api_keys.insert(
        "test-key".into(),
        ApiKeyConfig {
            name: "root".into(),
            permissions: vec!["*".into()],
            rate_limit: None,
        },
    );
    let auth = Arc::new(AuthManager::new(config));
    let token = |sub, role| auth.create_role_token(sub, sub, role).unwrap();
    let root = token("root", Role::Admin);
    let observer = token("observer", Role::Viewer);
    let tenant_user = token("tenant-user", Role::Admin);
    assert!(auth
        .verify_token(&tenant_user)
        .unwrap()
        .allows("config:write"));
    let roleless = auth.create_token("root", "root", vec!["*".into()]).unwrap();
    let dir = std::env::temp_dir().join(format!("rusterisk-tenant-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let config = TenancyConfig {
        state_path: dir.join("tenants.sqlite"),
        platform_subjects: vec!["root".into(), "observer".into()],
    };
    let tenancy = Arc::new(Tenancy::open(&config).await.unwrap());
    let client = Client::builder().no_proxy().build().unwrap();
    let (base, unauthenticated) =
        serve(WsServer::new(WsConfig::default()).with_tenancy(tenancy.clone())).await;
    expect(client.get(format!("{base}/api/v1/tenants")), 401).await;
    expect(client.get(format!("{base}/api/v1/config")), 401).await;
    unauthenticated.abort();
    let _ = unauthenticated.await;

    let (base, task) = serve(
        WsServer::new(WsConfig::default())
            .with_auth(auth.clone())
            .with_tenancy(tenancy.clone()),
    )
    .await;
    let list = format!("{base}/api/v1/tenants");
    let a = format!("{list}/alpha");
    let b = format!("{list}/beta");
    let members = format!("{a}/members");
    expect(client.get(&list), 401).await;
    expect(client.get(&list).header("X-API-Key", "test-key"), 403).await;
    expect(client.get(&list).bearer_auth(&roleless), 403).await;
    expect(
        client
            .get(format!("{base}/api/v1/auth/me"))
            .bearer_auth(&tenant_user),
        200,
    )
    .await;
    assert_eq!(
        expect(client.get(&list).bearer_auth(&tenant_user), 200).await["tenants"],
        json!([])
    );
    for id in ["alpha", "beta"] {
        expect(
            client
                .post(&list)
                .bearer_auth(&root)
                .json(&json!({"id": id, "name": id})),
            201,
        )
        .await;
    }
    for (tenant, source) in [("alpha", "1001"), ("beta", "2001")] {
        tenancy
            .save_cdr(
                tenant,
                &TenantCdr {
                    id: "same-record-id".into(),
                    call_id: "same-call-id".into(),
                    source: source.into(),
                    destination: "1002".into(),
                    started_ms: 1,
                    answered_ms: Some(2),
                    ended_ms: 3,
                },
            )
            .await
            .unwrap();
    }
    let mut voicemail_ids = Vec::new();
    for (tenant, caller) in [("alpha", "1001"), ("beta", "2001")] {
        let store = Arc::new(pbx_voicemail::VoicemailStore::open(dir.join(tenant)).unwrap());
        store.ensure_mailbox("700", None).unwrap();
        let saved = store
            .save_message_from_samples("700", caller, None, &[0; 160])
            .unwrap();
        voicemail_ids.push(saved.id);
        tenancy.bind_voicemail(tenant, store).await.unwrap();
    }
    let a_messages = format!("{a}/voicemail/700/messages");
    let b_messages = format!("{b}/voicemail/700/messages");
    let a_cdrs = format!("{a}/cdrs");
    let b_cdrs = format!("{b}/cdrs");
    expect(client.get(&a_cdrs).bearer_auth(&tenant_user), 404).await;
    let viewer_scope = expect(client.get(&list).bearer_auth(&observer), 200).await;
    assert_eq!(viewer_scope["scope"], "platform");
    assert_eq!(viewer_scope["can_manage"], false);
    expect(client.get(&a).bearer_auth(&observer), 403).await;
    expect(
        client
            .post(&list)
            .bearer_auth(&observer)
            .json(&json!({"id":"gamma", "name":"Gamma"})),
        403,
    )
    .await;
    let assign = |role| {
        client
            .put(&members)
            .bearer_auth(&root)
            .json(&json!({"subject": "tenant-user", "role": role}))
    };
    let rename = |path: &str| {
        client
            .patch(path)
            .bearer_auth(&tenant_user)
            .json(&json!({"name":"Renamed"}))
    };
    expect(assign("viewer"), 200).await;
    let calls = expect(client.get(&a_cdrs).bearer_auth(&tenant_user), 200).await;
    assert_eq!(calls["cdrs"].as_array().unwrap().len(), 1);
    assert_eq!(calls["cdrs"][0]["source"], "1001");
    let messages = expect(client.get(&a_messages).bearer_auth(&tenant_user), 200).await;
    assert_eq!(messages["messages"].as_array().unwrap().len(), 1);
    assert_eq!(messages["messages"][0]["caller"], "1001");
    expect(client.get(&b_messages).bearer_auth(&tenant_user), 404).await;
    expect(
        client
            .get(format!("{a_messages}/{}/recording", voicemail_ids[1]))
            .bearer_auth(&tenant_user),
        404,
    )
    .await;
    let recording = client
        .get(format!("{a_messages}/{}/recording", voicemail_ids[0]))
        .bearer_auth(&tenant_user)
        .send()
        .await
        .unwrap();
    assert_eq!(recording.status(), 200);
    assert!(recording.bytes().await.unwrap().starts_with(b"RIFF"));
    expect(client.get(&b_cdrs).bearer_auth(&tenant_user), 404).await;
    let calls = expect(client.get(&b_cdrs).bearer_auth(&root), 200).await;
    assert_eq!(calls["cdrs"][0]["source"], "2001");
    let scope = expect(client.get(&list).bearer_auth(&tenant_user), 200).await;
    assert_eq!(scope["scope"], "tenant");
    assert_eq!(
        scope["tenants"],
        json!([{"id":"alpha","name":"alpha","role":"viewer","can_edit":false}])
    );
    expect(rename(&a), 403).await;
    expect(assign("admin"), 200).await;
    expect(rename(&a), 200).await;
    let foreign = expect(client.get(&b).bearer_auth(&tenant_user), 404).await;
    assert_eq!(
        foreign,
        expect(
            client
                .get(format!("{list}/missing"))
                .bearer_auth(&tenant_user),
            404
        )
        .await
    );
    expect(rename(&b), 404).await;
    expect(client.get(&members).bearer_auth(&tenant_user), 403).await;
    expect(
        client
            .put(&members)
            .bearer_auth(&tenant_user)
            .json(&json!({"subject":"another", "role":"admin"})),
        403,
    )
    .await;
    assert_eq!(
        expect(client.get(&members).bearer_auth(&root), 200).await["members"],
        json!([{"subject":"tenant-user", "role":"admin"}])
    );
    expect(
        client
            .get(format!("{base}/api/v1/config"))
            .bearer_auth(&tenant_user),
        403,
    )
    .await;
    expect(
        client
            .post(format!("{base}/api/v1/webrtc/offer"))
            .bearer_auth(&tenant_user),
        403,
    )
    .await;
    expect(
        client
            .get(format!("{base}/ws?token={tenant_user}"))
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
        403,
    )
    .await;
    expect(
        client
            .delete(&members)
            .bearer_auth(&root)
            .json(&json!({"subject":"tenant-user"})),
        200,
    )
    .await;
    expect(client.get(&a).bearer_auth(&tenant_user), 404).await;
    expect(client.get(&a_cdrs).bearer_auth(&tenant_user), 404).await;
    expect(client.get(&a_messages).bearer_auth(&tenant_user), 404).await;
    expect(rename(&a), 404).await;
    task.abort();
    let _ = task.await;

    let reopened = Arc::new(Tenancy::open(&config).await.unwrap());
    let (base, task) = serve(
        WsServer::new(WsConfig::default())
            .with_auth(auth)
            .with_tenancy(reopened),
    )
    .await;
    let list = format!("{base}/api/v1/tenants");
    assert_eq!(
        expect(client.get(&list).bearer_auth(&root), 200).await["tenants"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        expect(client.get(&list).bearer_auth(&tenant_user), 200).await["tenants"],
        json!([])
    );
    task.abort();
    let _ = task.await;
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn disabled_tenancy_preserves_anonymous_console_mode() {
    let (base, task) = serve(WsServer::new(WsConfig::default())).await;
    let client = Client::builder().no_proxy().build().unwrap();
    let scope = expect(client.get(format!("{base}/api/v1/tenants")), 200).await;
    assert_eq!(
        scope,
        json!({"enabled":false,"scope":"platform","can_manage":false,"tenants":[]})
    );
    assert_eq!(
        expect(client.get(format!("{base}/api/v1/auth/me")), 200).await["username"],
        "anonymous"
    );
    task.abort();
}
