use std::net::Ipv4Addr;
use std::sync::Arc;

use pbx_api::{
    ApiKeyConfig, AuthConfig, AuthManager, PostpaidPolicy, Role, Tenancy, TenancyConfig, TenantCdr,
    WholesaleCostBasis, WsConfig, WsServer,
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
async fn wholesale_billing_reads_are_tenant_scoped_and_page_only_retail_cdr_fields() {
    let mut auth_config = AuthConfig::default();
    auth_config.api_keys.insert(
        "billing-test-key".into(),
        ApiKeyConfig {
            name: "operator".into(),
            permissions: vec!["*".into()],
            rate_limit: None,
        },
    );
    let auth = Arc::new(AuthManager::new(auth_config));
    let root = auth
        .create_role_token("operator", "operator", Role::Admin)
        .unwrap();
    let member = auth
        .create_role_token("member", "member", Role::Admin)
        .unwrap();
    let member_without_billing = auth
        .create_role_token("member", "member", Role::Viewer)
        .unwrap();
    let dir = std::env::temp_dir().join(format!("rusterisk-billing-api-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let tenancy = Arc::new(
        Tenancy::open(&TenancyConfig {
            state_path: dir.join("tenants.sqlite"),
            platform_subjects: vec!["operator".into()],
        })
        .await
        .unwrap(),
    );
    let (base, task) = serve(
        WsServer::new(WsConfig::default())
            .with_auth(auth)
            .with_tenancy(tenancy.clone()),
    )
    .await;
    let client = Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let tenants = format!("{base}/api/v1/tenants");
    let alpha = format!("{tenants}/alpha/billing");
    let beta = format!("{tenants}/beta/billing");
    let members = format!("{tenants}/alpha/members");
    for id in ["alpha", "beta"] {
        expect(
            client
                .post(&tenants)
                .bearer_auth(&root)
                .json(&json!({"id": id, "name": id})),
            201,
        )
        .await;
    }
    expect(client.get(format!("{alpha}/balance")), 401).await;
    expect(
        client
            .get(format!("{alpha}/balance"))
            .header("X-API-Key", "billing-test-key"),
        403,
    )
    .await;
    expect(
        client.get(format!("{alpha}/balance")).bearer_auth(&member),
        404,
    )
    .await;
    expect(
        client
            .put(&members)
            .bearer_auth(&root)
            .json(&json!({"subject": "member", "role": "viewer"})),
        200,
    )
    .await;
    expect(
        client
            .get(format!("{alpha}/balance"))
            .bearer_auth(&member_without_billing),
        403,
    )
    .await;
    expect(
        client.get(format!("{beta}/balance")).bearer_auth(&member),
        404,
    )
    .await;
    assert_eq!(
        expect(
            client.get(format!("{beta}/balance")).bearer_auth(&root),
            200
        )
        .await,
        json!({"prepaid": null, "postpaid": null})
    );

    let amount = 9_007_199_254_741_003_i64;
    tenancy
        .credit_prepaid("alpha", "USD", uuid::Uuid::new_v4(), amount)
        .await
        .unwrap();
    let policy = PostpaidPolicy::new(6, 1000).unwrap();
    let timestamp = 1_780_000_000_000_i64;
    let (first, second) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
    for tenant in ["alpha", "beta"] {
        tenancy
            .configure_postpaid(tenant, "USD", policy, 1000)
            .await
            .unwrap();
        for (reference, elapsed) in [(first, 20), (second, 40)] {
            tenancy
                .reserve_postpaid_call(tenant, "USD", reference, 60_000)
                .await
                .unwrap();
            tenancy
                .advance_postpaid_call(tenant, reference, 0, 50)
                .await
                .unwrap();
            tenancy
                .pin_wholesale_cost_basis(
                    tenant,
                    reference,
                    &WholesaleCostBasis {
                        carrier: "private-carrier".into(),
                        currency: "USD".into(),
                        micros_per_minute: 75,
                    },
                )
                .await
                .unwrap();
            tenancy
                .save_cdr(
                    tenant,
                    &TenantCdr {
                        id: reference.to_string(),
                        call_id: tenant.into(),
                        source: "1002".into(),
                        destination: "1234".into(),
                        started_ms: timestamp - 100,
                        answered_ms: Some(timestamp - 80),
                        ended_ms: timestamp,
                    },
                )
                .await
                .unwrap();
            tenancy
                .finish_postpaid_call(tenant, reference, elapsed)
                .await
                .unwrap();
        }
    }
    let response = client
        .get(format!("{alpha}/balance"))
        .bearer_auth(&member)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let balance: Value = response.json().await.unwrap();
    assert_eq!(balance["prepaid"]["available_micros"], amount.to_string());
    assert_eq!(balance["postpaid"]["exposure_minor"], "66");
    assert_eq!(balance["postpaid"]["available_minor"], "934");

    let cdrs = |scope: &str| {
        client.get(format!("{scope}/cdrs")).query(&[
            ("from_ms", timestamp),
            ("until_ms", timestamp + 1),
            ("limit", 1),
        ])
    };
    expect(cdrs(&beta).bearer_auth(&member), 404).await;
    expect(cdrs(&alpha).bearer_auth(&member_without_billing), 403).await;
    let page = expect(cdrs(&alpha).bearer_auth(&member), 200).await;
    let row = &page["cdrs"][0];
    assert_eq!(row["call_id"], "alpha");
    assert_eq!(row["billing_mode"], "postpaid");
    assert!(
        row.get("carrier").is_none()
            && row.get("wholesale_micros").is_none()
            && row.get("margin_micros").is_none()
    );
    let cursor = &page["next_cursor"];
    let next = expect(
        cdrs(&alpha)
            .query(&[
                (
                    "before_ended_ms",
                    cursor["before_ended_ms"].as_i64().unwrap().to_string(),
                ),
                (
                    "before_id",
                    cursor["before_id"].as_str().unwrap().to_owned(),
                ),
            ])
            .bearer_auth(&member),
        200,
    )
    .await;
    assert_eq!(next["next_cursor"], Value::Null);
    assert_ne!(row["id"], next["cdrs"][0]["id"]);
    assert_eq!(next["cdrs"][0]["call_id"], "alpha");
    let mut charges = [
        row["retail_micros"].as_str().unwrap(),
        next["cdrs"][0]["retail_micros"].as_str().unwrap(),
    ];
    charges.sort();
    assert_eq!(charges, ["20", "40"]);
    expect(
        cdrs(&alpha)
            .query(&[("before_id", first.to_string())])
            .bearer_auth(&member),
        422,
    )
    .await;
    expect(
        client
            .delete(&members)
            .bearer_auth(&root)
            .json(&json!({"subject": "member"})),
        200,
    )
    .await;
    expect(
        client.get(format!("{alpha}/balance")).bearer_auth(&member),
        404,
    )
    .await;
    expect(cdrs(&alpha).bearer_auth(&member), 404).await;
    drop(client);
    task.abort();
    let _ = task.await;
    drop(tenancy);
    for attempt in 0..10 {
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) if cfg!(windows) && error.raw_os_error() == Some(32) && attempt < 9 => {
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            Err(error) => panic!("failed to remove billing test database: {error}"),
        }
    }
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
    let a_deck = format!("{a}/rate-decks/carrier");
    let b_deck = format!("{b}/rate-decks/carrier");
    let rate = |prefix: &str, currency: &str, micros, from: &str| {
        json!({
            "prefix": prefix, "currency": currency, "micros_per_minute": micros, "effective_from": from,
        })
    };
    let default_start = "2026-01-01T00:00:00Z";
    let alpha = json!({"rates": [rate("62", "USD", 7500, default_start), rate("622", "USD", 9000, "2026-02-01T00:00:00Z")]});
    let beta = json!({"rates": [rate("622", "USD", 1000, default_start)]});
    for (url, input) in [(&a_deck, &alpha), (&b_deck, &beta)] {
        expect(client.put(url).bearer_auth(&root).json(input), 200).await;
    }
    expect(client.get(&a_deck).bearer_auth(&tenant_user), 404).await;
    expect(client.get(&a_deck), 401).await;
    let a_profile = format!("{a}/routing-profiles/main");
    let b_profile = format!("{b}/routing-profiles/main");
    let alt_deck = format!("{a}/rate-decks/alternate");
    expect(
        client
            .put(&alt_deck)
            .bearer_auth(&root)
            .json(&json!({"rates": [rate("62", "USD", 4000, default_start)]})),
        200,
    )
    .await;
    let settings = json!({"currency": "USD", "carriers": [
        {"id":"carrier", "priority":0},
        {"id":"alternate", "priority":10,
         "rewrite":{"prefix":"62", "replacement":"0062"},
         "headers":[{"action":"set", "name":"X-Rusterisk-Route-Tier", "value":"wholesale"}]}
    ]});
    expect(
        client.put(&a_profile).bearer_auth(&root).json(&settings),
        200,
    )
    .await;
    expect(
        client.put(&b_profile).bearer_auth(&root).json(&settings),
        422,
    )
    .await;
    expect(
        client
            .put(&b_profile)
            .bearer_auth(&root)
            .json(&json!({"currency":"USD","carriers":[{"id":"carrier","priority":0}]})),
        200,
    )
    .await;
    let preview = |profile: &str, token: &str| {
        client
            .post(format!("{profile}/preview"))
            .bearer_auth(token)
            .json(&json!({"number":"+6221234", "at": default_start}))
    };
    expect(preview(&a_profile, &tenant_user), 404).await;
    let duplicate = json!({"rates":[rate("+62", "usd", 10, default_start), rate("62", "USD", 20, default_start)]});
    expect(client.put(&a_deck).bearer_auth(&root).json(&duplicate), 422).await;
    assert_eq!(
        expect(client.get(&a_deck).bearer_auth(&root), 200).await["rates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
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
    let ranked = expect(preview(&a_profile, &tenant_user), 200).await;
    assert_eq!(ranked["candidates"][0]["carrier"], "alternate");
    assert_eq!(ranked["candidates"][0]["outgoing_number"], "006221234");
    assert_eq!(ranked["candidates"][0]["headers"][0]["value"], "wholesale");
    assert_eq!(ranked["candidates"][1]["rate"]["micros_per_minute"], 7500);
    expect(preview(&b_profile, &tenant_user), 404).await;
    expect(
        client
            .put(&a_profile)
            .bearer_auth(&tenant_user)
            .json(&settings),
        403,
    )
    .await;
    let quote = |deck: &str, token: &str, currency: &str, at: &str| {
        client
            .post(format!("{deck}/quote"))
            .bearer_auth(token)
            .json(&json!({"number":"+6221234", "currency":currency, "at":at}))
    };
    assert_eq!(
        expect(quote(&a_deck, &tenant_user, "USD", default_start), 200).await["rate"]
            ["micros_per_minute"],
        7500
    );
    assert_eq!(
        expect(
            quote(&a_deck, &tenant_user, "USD", "2026-02-01T00:00:00Z"),
            200
        )
        .await["rate"]["micros_per_minute"],
        9000
    );
    assert_eq!(
        expect(quote(&a_deck, &tenant_user, "IDR", default_start), 200).await["rate"],
        Value::Null
    );
    expect(quote(&b_deck, &tenant_user, "USD", default_start), 404).await;
    expect(
        client.put(&a_deck).bearer_auth(&tenant_user).json(&beta),
        403,
    )
    .await;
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
    expect(quote(&a_deck, &tenant_user, "USD", default_start), 404).await;
    expect(preview(&a_profile, &tenant_user), 404).await;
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
    for (tenant, amount) in [("alpha", 4000), ("beta", 1000)] {
        let profile = format!("{list}/{tenant}/routing-profiles/main");
        assert_eq!(
            expect(preview(&profile, &root), 200).await["candidates"][0]["rate"]
                ["micros_per_minute"],
            amount
        );
    }
    for (tenant, amount) in [("alpha", 7500), ("beta", 1000)] {
        let deck = format!("{list}/{tenant}/rate-decks/carrier");
        assert_eq!(
            expect(quote(&deck, &root, "USD", default_start), 200).await["rate"]
                ["micros_per_minute"],
            amount
        );
    }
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
