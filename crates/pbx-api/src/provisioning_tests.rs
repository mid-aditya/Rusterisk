use std::sync::Arc;

use pbx_core::{Aor, Auth, Endpoint, Trunk, TrunkDirection};

use super::*;
use crate::{AuthConfig, AuthManager, Role, WsConfig, WsServer};

fn fixture() -> (ProvisioningConfig, EndpointStore) {
    let accounts = EndpointStore::new();
    let mut devices = Vec::new();
    for (index, vendor) in [
        Vendor::Yealink,
        Vendor::Fanvil,
        Vendor::Grandstream,
        Vendor::CiscoMpp,
    ]
    .into_iter()
    .enumerate()
    {
        let aor = format!("10{index:02}");
        let endpoint = format!("phone-{index}");
        let auth = format!("device-auth-{index}");
        accounts
            .add_auth(Auth::new(
                &auth,
                format!("login-{index}"),
                if index == 0 {
                    "sip-pass-yealink"
                } else {
                    "sip<xml&pass>"
                },
            ))
            .unwrap();
        accounts
            .add_endpoint(Endpoint::new(&endpoint).with_aor(&aor).with_auth(&auth))
            .unwrap();
        accounts.add_aor(Aor::new(&aor, &endpoint)).unwrap();
        devices.push(ProvisioningDeviceConfig {
            mac: format!("02:00:00:00:00:{index:02x}"),
            vendor,
            endpoint,
            token_env: index.to_string(),
            label: None,
        });
    }
    (
        ProvisioningConfig {
            sip_host: "sip.example.test".into(),
            sip_port: 5061,
            transport: Some(Transport::Tls),
            devices,
        },
        accounts,
    )
}

fn token(key: &str) -> Option<String> {
    Some(format!("test-provisioning-token-{key}-eeeeeeeeeeee"))
}

#[tokio::test]
async fn provisioning_serves_only_authenticated_device_profiles_and_redacts_inventory() {
    let (config, accounts) = fixture();
    let provisioning = Arc::new(Provisioning::build(&config, &accounts, token).unwrap());
    let auth = Arc::new(AuthManager::new(AuthConfig::default()));
    let admin = auth
        .create_role_token("admin", "Administrator", Role::Admin)
        .unwrap();
    let viewer = auth
        .create_role_token("viewer", "Viewer", Role::Viewer)
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let ws = WsServer::new(WsConfig::default())
        .with_provisioning(provisioning)
        .with_auth(auth);
    let handle = ws.serve_listener(listener);
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let first = format!("{base}/provision/020000000000.cfg");
    let response = client.get(&first).send().await.unwrap();
    assert_eq!(response.status(), 401);
    assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
    assert_eq!(
        client
            .get(&first)
            .basic_auth("020000000000", token("1"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(&first)
            .basic_auth("020000000001", token("1"))
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        client
            .get(&first)
            .bearer_auth(&admin)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    for (index, (name, marker)) in [
        (
            "020000000000.cfg",
            "account.1.sip_server.1.transport_type = 2",
        ),
        ("020000000001.cfg", "<Register_User>login-1</Register_User>"),
        ("cfg020000000002.xml", "<P47>sip.example.test:5061</P47>"),
        (
            "020000000003.xml",
            "<SIP_Transport_1_>TLS</SIP_Transport_1_>",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let response = client
            .get(format!("{base}/provision/{name}"))
            .basic_auth(format!("0200000000{index:02}"), token(&index.to_string()))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{name}");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let profile = response.text().await.unwrap();
        assert!(profile.contains(marker));
        assert!(profile.contains(if index == 0 {
            "sip-pass-yealink"
        } else {
            "sip&lt;xml&amp;pass&gt;"
        }));
    }
    let inventory = format!("{base}{INVENTORY_PATH}");
    assert_eq!(client.get(&inventory).send().await.unwrap().status(), 401);
    assert_eq!(
        client
            .get(&inventory)
            .bearer_auth(viewer)
            .send()
            .await
            .unwrap()
            .status(),
        403
    );
    let list = client
        .get(&inventory)
        .bearer_auth(admin)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let devices: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(devices.as_array().unwrap().len(), 4);
    for secret in ["sip-pass", "sip&lt;", "test-provisioning-token", "login-1"] {
        assert!(!list.contains(secret));
    }
    handle.abort();
    let _ = handle.await;
}

#[test]
fn provisioning_rejects_credential_reuse_and_trunks() {
    let (config, accounts) = fixture();
    assert!(matches!(
        Provisioning::build(&config, &accounts, |_| token("shared")),
        Err(ProvisioningError::Token(_))
    ));
    let trunk = Endpoint::new("carrier").with_auth("device-auth-0");
    accounts.add_endpoint(trunk).unwrap();
    accounts
        .add_trunk(Trunk::new("carrier", "carrier").with_direction(TrunkDirection::Inbound))
        .unwrap();
    assert!(matches!(
        Provisioning::build(&config, &accounts, token),
        Err(ProvisioningError::Endpoint(_))
    ));
}
