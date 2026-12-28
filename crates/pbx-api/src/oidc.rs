use std::collections::HashMap;
use std::time::Duration;

use axum::extract::{Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openidconnect::core::{
    CoreAuthenticationFlow, CoreClient, CoreJwsSigningAlgorithm, CoreProviderMetadata,
};
use openidconnect::{
    AuthorizationCode, ClientId, ClientSecret, CsrfToken, EndpointMaybeSet, EndpointNotSet,
    EndpointSet, IssuerUrl, Nonce, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, TokenResponse,
};
use serde::Deserialize;
use serde_json::json;

use crate::audit::AuditAction;
use crate::auth::Role;
use crate::federation::{
    add_cookie, https_url, private_response, read_cookie, redeem, valid_ticket, Identity, Tickets,
    HANDSHAKE_SECONDS, RECEIPT_SECONDS,
};
use crate::ws::WsState;

const CONFIG: &str = "/api/v1/auth/oidc";
const START: &str = "/api/v1/auth/oidc/start";
const CALLBACK: &str = "/api/v1/auth/oidc/callback";
const SESSION: &str = "/api/v1/auth/oidc/session";
const STATE_COOKIE: &str = "__Host-rusterisk-oidc-state";
const SESSION_COOKIE: &str = "__Host-rusterisk-oidc-session";
type DiscoveredClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret_env: String,
    pub redirect_uri: String,
    pub required_acr: Option<String>,
    #[serde(rename = "user")]
    pub users: Vec<OidcUserConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OidcUserConfig {
    pub subject: String,
    pub name: String,
    pub role: Role,
}

#[derive(Debug, thiserror::Error)]
pub enum OidcConfigError {
    #[error("OIDC requires HTTPS issuer and redirect URLs; the redirect path must be /api/v1/auth/oidc/callback")]
    Url,
    #[error("OIDC requires a client ID, an environment variable holding its secret, and at least one mapped user")]
    Required,
    #[error("OIDC contains an invalid or duplicate subject mapping")]
    Subject,
    #[error("OIDC provider discovery failed; check the issuer, TLS trust, and discovery document")]
    Discovery,
    #[error("OIDC provider must advertise HTTPS authorization and token endpoints")]
    Endpoints,
}

pub struct Oidc {
    client: DiscoveredClient,
    http: reqwest::Client,
    users: HashMap<String, OidcUserConfig>,
    required_acr: Option<String>,
    console_origin: String,
    pending: Tickets<Handshake>,
    receipts: Tickets<Identity>,
    exchanges: tokio::sync::Semaphore,
}

struct Handshake {
    nonce: Nonce,
    verifier: PkceCodeVerifier,
}

impl Oidc {
    pub async fn discover(config: OidcConfig) -> Result<Self, OidcConfigError> {
        let issuer = IssuerUrl::new(config.issuer).map_err(|_| OidcConfigError::Url)?;
        let redirect = RedirectUrl::new(config.redirect_uri).map_err(|_| OidcConfigError::Url)?;
        if !https_url(issuer.url())
            || issuer.url().query().is_some()
            || !https_url(redirect.url())
            || redirect.url().query().is_some()
            || redirect.url().path() != CALLBACK
        {
            return Err(OidcConfigError::Url);
        }
        if config.client_id.trim().is_empty()
            || config.users.is_empty()
            || config
                .required_acr
                .as_ref()
                .is_some_and(|acr| acr.trim().is_empty())
        {
            return Err(OidcConfigError::Required);
        }
        let secret =
            std::env::var(config.client_secret_env).map_err(|_| OidcConfigError::Required)?;
        if secret.is_empty() {
            return Err(OidcConfigError::Required);
        }
        let mut users = HashMap::new();
        for user in config.users {
            if user.subject.is_empty()
                || user.subject.len() > 120
                || !user.subject.bytes().all(|byte| byte.is_ascii_graphic())
                || user.name.trim().is_empty()
                || users.contains_key(&user.subject)
            {
                return Err(OidcConfigError::Subject);
            }
            users.insert(user.subject.clone(), user);
        }
        let http = reqwest::Client::builder()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|_| OidcConfigError::Discovery)?;
        let metadata = CoreProviderMetadata::discover_async(issuer, &http)
            .await
            .map_err(|_| OidcConfigError::Discovery)?;
        if !https_url(metadata.authorization_endpoint().url())
            || !metadata
                .token_endpoint()
                .is_some_and(|url| https_url(url.url()))
        {
            return Err(OidcConfigError::Endpoints);
        }
        let console_origin = redirect.url().origin().ascii_serialization();
        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(config.client_id),
            Some(ClientSecret::new(secret)),
        )
        .set_redirect_uri(redirect);
        Ok(Self {
            client,
            http,
            users,
            required_acr: config.required_acr,
            console_origin,
            pending: Tickets::new(),
            receipts: Tickets::new(),
            exchanges: tokio::sync::Semaphore::new(16),
        })
    }

    fn start(&self) -> Option<(reqwest::Url, String)> {
        let (challenge, verifier) = PkceCodeChallenge::new_random_sha256();
        let mut request = self
            .client
            .authorize_url(
                CoreAuthenticationFlow::AuthorizationCode,
                CsrfToken::new_random,
                Nonce::new_random,
            )
            .set_pkce_challenge(challenge);
        if let Some(acr) = &self.required_acr {
            request = request.add_extra_param("acr_values", acr.clone());
        }
        let (url, state, nonce) = request.url();
        self.pending.insert(
            state.secret().clone(),
            Handshake { nonce, verifier },
            HANDSHAKE_SECONDS,
        )?;
        Some((url, state.secret().clone()))
    }

    async fn exchange(&self, state: &str, browser_state: &str, code: String) -> Option<String> {
        if !valid_ticket(state)
            || !valid_ticket(browser_state)
            || CsrfToken::new(state.to_owned()) != CsrfToken::new(browser_state.to_owned())
            || code.is_empty()
            || code.len() > 4096
        {
            return None;
        }
        let handshake = self.pending.take(state)?;
        let _permit = self.exchanges.try_acquire().ok()?;
        let token = self
            .client
            .exchange_code(AuthorizationCode::new(code))
            .ok()?
            .set_pkce_verifier(handshake.verifier)
            .request_async(&self.http)
            .await
            .ok()?;
        let id_token = token.id_token()?;
        if id_token.signing_alg().ok()? != &CoreJwsSigningAlgorithm::RsaSsaPkcs1V15Sha256 {
            return None;
        }
        let verifier = self.client.id_token_verifier();
        let claims = id_token.claims(&verifier, &handshake.nonce).ok()?;
        if let Some(hash) = claims.access_token_hash() {
            let actual = openidconnect::AccessTokenHash::from_token(
                openidconnect::OAuth2TokenResponse::access_token(&token),
                id_token.signing_alg().ok()?,
                id_token.signing_key(&verifier).ok()?,
            )
            .ok()?;
            if &actual != hash {
                return None;
            }
        }
        if self.required_acr.as_ref().is_some_and(|expected| {
            claims.auth_context_ref().map(|acr| acr.as_str()) != Some(expected.as_str())
        }) {
            return None;
        }
        let user = self.users.get(claims.subject().as_str())?;
        let identity = Identity {
            subject: format!("oidc:{}", user.subject),
            name: user.name.clone(),
            role: user.role,
        };
        let receipt = CsrfToken::new_random().secret().clone();
        self.receipts
            .insert(receipt.clone(), identity, RECEIPT_SECONDS)?;
        Some(receipt)
    }
}

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route(CONFIG, get(enabled))
        .route(START, get(start))
        .route(CALLBACK, get(callback))
        .route(SESSION, post(session))
}

pub(crate) fn public_route(path: &str) -> Option<&'static str> {
    match path {
        CONFIG => Some(CONFIG),
        START => Some(START),
        CALLBACK => Some(CALLBACK),
        SESSION => Some(SESSION),
        _ => None,
    }
}

async fn enabled(State(state): State<WsState>) -> Response {
    private_response(Json(json!({ "enabled": state.oidc.is_some() })))
}

async fn start(State(state): State<WsState>) -> Response {
    let Some(oidc) = state.oidc else {
        return private_response(StatusCode::NOT_FOUND);
    };
    let Some((url, nonce)) = oidc.start() else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let mut response = private_response(Redirect::to(url.as_str()));
    add_cookie(&mut response, STATE_COOKIE, &nonce, HANDSHAKE_SECONDS);
    response
}

#[derive(Deserialize)]
struct Callback {
    code: Option<String>,
    state: Option<String>,
}

async fn callback(
    State(state): State<WsState>,
    headers: HeaderMap,
    query: Result<Query<Callback>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return private_response(StatusCode::NOT_FOUND);
    };
    let receipt = match (query, read_cookie(&headers, STATE_COOKIE)) {
        (
            Ok(Query(Callback {
                code: Some(code),
                state: Some(state),
            })),
            Some(browser),
        ) => oidc.exchange(&state, browser, code).await,
        _ => None,
    };
    let mut response = private_response(Redirect::to(if receipt.is_some() {
        "/?oidc=ok"
    } else {
        "/?oidc=failed"
    }));
    add_cookie(&mut response, STATE_COOKIE, "", 0);
    if let Some(receipt) = receipt {
        add_cookie(&mut response, SESSION_COOKIE, &receipt, RECEIPT_SECONDS);
    } else if let Some(audit) = state.audit {
        audit
            .record(
                AuditAction::Login,
                None,
                &Method::GET,
                CALLBACK,
                StatusCode::UNAUTHORIZED,
            )
            .await;
    }
    response
}

async fn session(State(state): State<WsState>, headers: HeaderMap) -> Response {
    let Some(oidc) = state.oidc.as_ref() else {
        return private_response(StatusCode::NOT_FOUND);
    };
    redeem(
        &state,
        &headers,
        &oidc.console_origin,
        &oidc.receipts,
        SESSION_COOKIE,
        SESSION,
    )
    .await
}
