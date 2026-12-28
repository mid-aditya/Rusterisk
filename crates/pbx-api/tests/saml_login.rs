use std::{fs, path::PathBuf, sync::Arc, time::Duration};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use pbx_api::{
    AuthConfig, AuthManager, Role, Saml, SamlConfig, SamlUserConfig, WsConfig, WsServer,
};
use reqwest::{header, redirect::Policy, Response, StatusCode, Url};
use samael::idp::{AuthnResponseParams, IdentityProvider, SpMetadata, UnverifiedAuthnRequest};
use samael::{Binding, CertificateParams, KeySpec, NameIdFormat, PrivateKey};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use uuid::Uuid;

const CONSOLE_ORIGIN: &str = "https://console.example.test";
const SP_ENTITY: &str = "https://console.example.test/api/v1/auth/saml/metadata";
const ACS_PATH: &str = "/api/v1/auth/saml/acs";
const IDP_ENTITY: &str = "https://idp.example.test/metadata";
const IDP_SSO: &str = "https://idp.example.test/sso";
const AUTHN_CONTEXT: &str = "urn:oasis:names:tc:SAML:2.0:ac:classes:PasswordProtectedTransport";
const NAME_ID: &str = "test-viewer";
const NAME: &str = "SAML Viewer";

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn browser_cookie<'a>(response: &'a Response, name: &str) -> &'a str {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .filter_map(|value| value.split(';').next())
        .find(|cookie| cookie.split_once('=').is_some_and(|(key, _)| key == name))
        .unwrap_or_else(|| panic!("missing {name} cookie"))
}

#[tokio::test]
async fn signed_saml_login_issues_a_role_token_from_a_single_use_receipt() {
    let path = std::env::temp_dir().join(format!("rusterisk-saml-{}", Uuid::new_v4()));
    fs::create_dir(&path).expect("create SAML test directory");
    let files = TestDir(path);
    let idp = IdentityProvider::with_self_signed(
        PrivateKey::generate(KeySpec::EcP256).expect("generate IdP key"),
        &CertificateParams::new("Rusterisk test IdP", 1),
    )
    .expect("create IdP with signing certificate");
    let cert = idp.certificate().to_base64();
    let redirect_binding = Binding::HttpRedirect.uri();
    let idp_metadata_path = files.0.join("idp.xml");
    fs::write(
        &idp_metadata_path,
        format!(
            r#"<md:EntityDescriptor xmlns:md="urn:oasis:names:tc:SAML:2.0:metadata"
    xmlns:ds="http://www.w3.org/2000/09/xmldsig#" entityID="{IDP_ENTITY}">
  <md:IDPSSODescriptor protocolSupportEnumeration="urn:oasis:names:tc:SAML:2.0:protocol">
    <md:KeyDescriptor use="signing">
      <ds:KeyInfo><ds:X509Data><ds:X509Certificate>{cert}</ds:X509Certificate></ds:X509Data></ds:KeyInfo>
    </md:KeyDescriptor>
    <md:SingleSignOnService Binding="{redirect_binding}" Location="{IDP_SSO}"/>
  </md:IDPSSODescriptor>
</md:EntityDescriptor>"#
        ),
    )
    .expect("write IdP metadata");

    // Keep protocol URLs and the browser Origin on HTTPS while using loopback HTTP for transport.
    let acs_url = format!("{CONSOLE_ORIGIN}{ACS_PATH}");
    let saml = Saml::open(SamlConfig {
        entity_id: SP_ENTITY.into(),
        acs_url: acs_url.clone(),
        idp_metadata_path,
        replay_path: files.0.join("replay.sqlite"),
        required_authn_context: Some(AUTHN_CONTEXT.into()),
        users: vec![SamlUserConfig {
            name_id: NAME_ID.into(),
            name: NAME.into(),
            role: Role::Viewer,
        }],
    })
    .await
    .expect("open SAML configuration");
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind test console");
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = WsServer::new(WsConfig::default())
        .with_saml(Arc::new(saml))
        .with_auth(Arc::new(AuthManager::new(AuthConfig::default())))
        .serve_listener(listener);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("build HTTP client");

    let metadata = client
        .get(format!("{base}/api/v1/auth/saml/metadata"))
        .send()
        .await
        .expect("get SP metadata");
    assert_eq!(metadata.status(), StatusCode::OK, "SP metadata");
    let sp = SpMetadata::from_xml(&metadata.text().await.unwrap()).expect("parse SP metadata");

    let start = client
        .get(format!("{base}/api/v1/auth/saml/start"))
        .send()
        .await
        .expect("start SAML login");
    assert_eq!(start.status(), StatusCode::SEE_OTHER, "SAML start");
    let location = start.headers()[header::LOCATION].to_str().unwrap();
    let mut target = Url::parse(location).expect("parse IdP redirect URL");
    let relay = target
        .query_pairs()
        .find(|(key, _)| key == "RelayState")
        .expect("RelayState in IdP redirect")
        .1
        .into_owned();
    target.set_query(None);
    assert_eq!(target.as_str(), IDP_SSO);
    let state_cookie = browser_cookie(&start, "__Host-rusterisk-saml-state");
    assert_eq!(state_cookie.split_once('=').unwrap().1, relay);

    let request = UnverifiedAuthnRequest::from_redirect_url(location)
        .expect("decode AuthnRequest")
        .validate_unsigned(&sp, IDP_SSO)
        .expect("IdP validates AuthnRequest against SP metadata");
    assert_eq!(request.sp_entity_id(), SP_ENTITY);
    assert_eq!(request.acs_url(), acs_url);
    assert_eq!(request.acs_binding(), Binding::HttpPost.uri());
    // for_request binds InResponseTo and signs both elements when WantAssertionsSigned is true.
    let params = AuthnResponseParams::for_request(IDP_ENTITY, &request, NAME_ID)
        .name_id_format(NameIdFormat::Persistent.uri())
        .authn_context_class_ref(AUTHN_CONTEXT);
    let signed = idp
        .sign_authn_response(&params)
        .expect("sign SAML response");
    let encoded = STANDARD.encode(signed);
    let acs = client
        .post(format!("{base}{ACS_PATH}"))
        .header(header::COOKIE, state_cookie)
        .form(&[
            ("SAMLResponse", encoded.as_str()),
            ("RelayState", relay.as_str()),
        ])
        .send()
        .await
        .expect("post signed response to ACS");
    assert_eq!(acs.status(), StatusCode::SEE_OTHER, "SAML ACS");
    assert_eq!(acs.headers()[header::LOCATION], "/?saml=ok");
    let receipt = browser_cookie(&acs, "__Host-rusterisk-saml-session");

    let redeem = |origin: &str| {
        client
            .post(format!("{base}/api/v1/auth/saml/session"))
            .header(header::ORIGIN, origin)
            .header(header::COOKIE, receipt)
    };
    let wrong_origin = redeem("https://other.example.test").send().await.unwrap();
    assert_eq!(wrong_origin.status(), StatusCode::FORBIDDEN, "wrong Origin");
    let session = redeem(CONSOLE_ORIGIN).send().await.expect("redeem receipt");
    assert_eq!(session.status(), StatusCode::OK, "SAML session");
    let body: Value = session.json().await.expect("read SAML session");
    let token = body["token"].as_str().expect("session bearer token");

    let me = client
        .get(format!("{base}/api/v1/auth/me"))
        .bearer_auth(token)
        .send()
        .await
        .expect("get SAML user identity");
    assert_eq!(me.status(), StatusCode::OK, "auth/me with SAML token");
    let me: Value = me.json().await.expect("read SAML user identity");
    assert_eq!(me["authenticated"], true);
    assert_eq!(me["username"], format!("saml:{NAME_ID}"));
    assert_eq!(me["name"], NAME);
    assert_eq!(me["role"], "viewer");
    assert_eq!(me["permissions"], json!(Role::Viewer.permissions()));

    let reused = redeem(CONSOLE_ORIGIN).send().await.expect("reuse receipt");
    assert_eq!(reused.status(), StatusCode::UNAUTHORIZED, "reused receipt");

    server.abort();
    let _ = server.await;
}
