use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Form, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openidconnect::CsrfToken;
use samael::prelude::*;
use serde::Deserialize;
use serde_json::json;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::audit::AuditAction;
use crate::auth::Role;
use crate::federation::{
    add_cookie, add_cross_site_cookie, https_url, private_response, read_cookie, redeem,
    valid_ticket, Identity, Tickets, HANDSHAKE_SECONDS, RECEIPT_SECONDS,
};
use crate::ws::WsState;

const CONFIG: &str = "/api/v1/auth/saml";
const START: &str = "/api/v1/auth/saml/start";
const ACS: &str = "/api/v1/auth/saml/acs";
const SESSION: &str = "/api/v1/auth/saml/session";
const METADATA: &str = "/api/v1/auth/saml/metadata";
const STATE_COOKIE: &str = "__Host-rusterisk-saml-state";
const SESSION_COOKIE: &str = "__Host-rusterisk-saml-session";
const MAX_METADATA_BYTES: u64 = 512 * 1024;
const MAX_FORM_BYTES: usize = 256 * 1024;
const MAX_ASSERTION_LIFETIME: i64 = 3600;
const PERSISTENT_NAME_ID: &str = "urn:oasis:names:tc:SAML:2.0:nameid-format:persistent";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamlConfig {
    pub entity_id: String,
    pub acs_url: String,
    pub idp_metadata_path: PathBuf,
    pub replay_path: PathBuf,
    pub required_authn_context: Option<String>,
    #[serde(rename = "user")]
    pub users: Vec<SamlUserConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SamlUserConfig {
    pub name_id: String,
    pub name: String,
    pub role: Role,
}

#[derive(Debug, thiserror::Error)]
pub enum SamlConfigError {
    #[error(
        "SAML requires a configured entity ID and an HTTPS ACS URL ending in /api/v1/auth/saml/acs"
    )]
    Url,
    #[error("SAML requires an IdP metadata file with a signing certificate and an HTTPS HTTP-Redirect endpoint")]
    Metadata,
    #[error("SAML requires at least one unique persistent NameID mapping")]
    Users,
    #[error("SAML requires a persistent SQLite replay path")]
    ReplayPath,
    #[error("cannot open SAML replay database: {0}")]
    Replay(#[from] sqlx::Error),
}

pub struct Saml {
    provider: ServiceProvider,
    console_origin: String,
    users: HashMap<String, SamlUserConfig>,
    required_context: Option<String>,
    requests: Tickets<String>,
    receipts: Tickets<Identity>,
    replay: SqlitePool,
    verification: Arc<tokio::sync::Semaphore>,
}

impl Saml {
    pub async fn open(config: SamlConfig) -> Result<Self, SamlConfigError> {
        let acs = reqwest::Url::parse(&config.acs_url).map_err(|_| SamlConfigError::Url)?;
        if !https_url(&acs)
            || acs.path() != ACS
            || acs.query().is_some()
            || config.entity_id.trim().is_empty()
        {
            return Err(SamlConfigError::Url);
        }
        let mut users = HashMap::new();
        for user in config.users {
            if user.name_id.is_empty()
                || user.name_id.len() > 120
                || !user.name_id.bytes().all(|byte| byte.is_ascii_graphic())
                || user.name.trim().is_empty()
                || users.contains_key(&user.name_id)
            {
                return Err(SamlConfigError::Users);
            }
            users.insert(user.name_id.clone(), user);
        }
        if users.is_empty()
            || config
                .required_authn_context
                .as_ref()
                .is_some_and(|value| value.trim().is_empty())
        {
            return Err(SamlConfigError::Users);
        }
        let file =
            std::fs::File::open(config.idp_metadata_path).map_err(|_| SamlConfigError::Metadata)?;
        let mut xml = String::new();
        file.take(MAX_METADATA_BYTES + 1)
            .read_to_string(&mut xml)
            .map_err(|_| SamlConfigError::Metadata)?;
        if xml.len() as u64 > MAX_METADATA_BYTES {
            return Err(SamlConfigError::Metadata);
        }
        let idp = EntityDescriptor::from_xml(&xml).map_err(|_| SamlConfigError::Metadata)?;
        let provider = ServiceProvider::builder(config.entity_id, config.acs_url)
            .authn_name_id_format(PERSISTENT_NAME_ID)
            .require_assertions_signed(true)
            .enforce_certificate_validity(true)
            .build_with_idp(idp)
            .map_err(|_| SamlConfigError::Metadata)?;
        if redirect_target(&provider).is_none() {
            return Err(SamlConfigError::Metadata);
        }
        let replay = Self::open_replay(&config.replay_path).await?;
        Ok(Self {
            provider,
            console_origin: acs.origin().ascii_serialization(),
            users,
            required_context: config.required_authn_context,
            requests: Tickets::new(),
            receipts: Tickets::new(),
            replay,
            verification: Arc::new(tokio::sync::Semaphore::new(8)),
        })
    }

    async fn open_replay(path: &std::path::Path) -> Result<SqlitePool, SamlConfigError> {
        if path.as_os_str().is_empty() || path == std::path::Path::new(":memory:") {
            return Err(SamlConfigError::ReplayPath);
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(2));
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(3))
            .connect_with(options)
            .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS console_saml_replay (
            issuer TEXT NOT NULL, assertion_id TEXT NOT NULL, expires INTEGER NOT NULL,
            PRIMARY KEY(issuer, assertion_id)
        )",
        )
        .execute(&pool)
        .await?;
        Ok(pool)
    }

    async fn verify(&self, form: SamlForm, cookie: &str) -> Option<String> {
        if !valid_ticket(&form.relay_state)
            || CsrfToken::new(form.relay_state.clone()) != CsrfToken::new(cookie.to_owned())
        {
            return None;
        }
        let permit = self.verification.clone().try_acquire_owned().ok()?;
        let request = self.requests.take(&form.relay_state)?;
        let provider = self.provider.clone();
        let assertion = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            provider
                .parse_post_response(&form.saml_response, ExpectedRequest::One(&request))
                .ok()
        })
        .await
        .ok()??;
        if !assertion.response_was_signed()
            || !assertion.assertion_was_signed()
            || assertion.subject_confirmation_data().address.is_some()
            || assertion.subject_name_id_format() != Some(PERSISTENT_NAME_ID)
            || self
                .required_context
                .as_deref()
                .is_some_and(|expected| assertion.authn_context_class_ref() != Some(expected))
        {
            return None;
        }
        let name_id = assertion.assertion().subject.as_ref()?.name_id.as_ref()?;
        if name_id
            .sp_name_qualifier
            .as_deref()
            .is_some_and(|sp| sp != self.provider.entity_id())
            || name_id
                .name_qualifier
                .as_deref()
                .is_some_and(|idp| idp != self.provider.idp_entity_id())
        {
            return None;
        }
        let user = self.users.get(assertion.subject_name_id()?)?;
        let now = chrono::Utc::now().timestamp();
        let expires = assertion.replay_until().as_second().saturating_add(1);
        if expires <= now
            || expires > now.saturating_add(MAX_ASSERTION_LIFETIME)
            || assertion.assertion_id().len() > 256
        {
            return None;
        }
        match reserve_assertion(
            &self.replay,
            self.provider.idp_entity_id(),
            assertion.assertion_id(),
            now,
            expires,
        )
        .await
        {
            Ok(true) => {}
            Ok(false) => return None,
            Err(_) => {
                tracing::warn!("console SAML replay database unavailable");
                return None;
            }
        }
        let receipt = CsrfToken::new_random().secret().clone();
        self.receipts.insert(
            receipt.clone(),
            Identity {
                subject: format!("saml:{}", user.name_id),
                name: user.name.clone(),
                role: user.role,
            },
            RECEIPT_SECONDS,
        )?;
        Some(receipt)
    }
}

async fn reserve_assertion(
    pool: &SqlitePool,
    issuer: &str,
    id: &str,
    now: i64,
    expires: i64,
) -> Result<bool, sqlx::Error> {
    let mut txn = pool.begin().await?;
    sqlx::query("DELETE FROM console_saml_replay WHERE expires <= ?")
        .bind(now)
        .execute(&mut *txn)
        .await?;
    let result = sqlx::query("INSERT INTO console_saml_replay (issuer, assertion_id, expires) VALUES (?, ?, ?) ON CONFLICT DO NOTHING")
        .bind(issuer).bind(id).bind(expires).execute(&mut *txn).await?;
    txn.commit().await?;
    Ok(result.rows_affected() == 1)
}

fn redirect_target(provider: &ServiceProvider) -> Option<&str> {
    let target = provider.idp_sso_url(Binding::HttpRedirect)?;
    https_url(&reqwest::Url::parse(target).ok()?).then_some(target)
}

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route(CONFIG, get(enabled))
        .route(START, get(start))
        .route(ACS, post(acs).layer(DefaultBodyLimit::max(MAX_FORM_BYTES)))
        .route(SESSION, post(session))
        .route(METADATA, get(metadata))
}

pub(crate) fn public_route(path: &str) -> Option<&'static str> {
    match path {
        CONFIG => Some(CONFIG),
        START => Some(START),
        ACS => Some(ACS),
        SESSION => Some(SESSION),
        METADATA => Some(METADATA),
        _ => None,
    }
}

async fn enabled(State(state): State<WsState>) -> Response {
    private_response(Json(json!({ "enabled": state.saml.is_some() })))
}

async fn metadata(State(state): State<WsState>) -> Response {
    let Some(saml) = state.saml else {
        return private_response(StatusCode::NOT_FOUND);
    };
    match saml
        .provider
        .metadata()
        .ok()
        .and_then(|metadata| metadata.to_xml_document().ok())
    {
        Some(xml) => private_response((
            [(header::CONTENT_TYPE, "application/samlmetadata+xml")],
            xml,
        )),
        None => private_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn start(State(state): State<WsState>) -> Response {
    let Some(saml) = state.saml else {
        return private_response(StatusCode::NOT_FOUND);
    };
    let Some(target) = redirect_target(&saml.provider) else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let Ok(request) = saml.provider.make_authn_request(target) else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let relay = CsrfToken::new_random().secret().clone();
    let Ok(url) = saml.provider.redirect_authn_request(&request, &relay) else {
        return private_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    if saml
        .requests
        .insert(relay.clone(), request.id, HANDSHAKE_SECONDS)
        .is_none()
    {
        return private_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    let mut response = private_response(Redirect::to(&url));
    add_cross_site_cookie(&mut response, STATE_COOKIE, &relay, HANDSHAKE_SECONDS);
    response
}

#[derive(Deserialize)]
struct SamlForm {
    #[serde(rename = "SAMLResponse")]
    saml_response: String,
    #[serde(rename = "RelayState")]
    relay_state: String,
}

async fn acs(
    State(state): State<WsState>,
    headers: HeaderMap,
    form: Result<Form<SamlForm>, axum::extract::rejection::FormRejection>,
) -> Response {
    let Some(saml) = state.saml.as_ref() else {
        return private_response(StatusCode::NOT_FOUND);
    };
    let receipt = match (form, read_cookie(&headers, STATE_COOKIE)) {
        (Ok(Form(form)), Some(cookie)) => saml.verify(form, cookie).await,
        _ => None,
    };
    let mut response = private_response(Redirect::to(if receipt.is_some() {
        "/?saml=ok"
    } else {
        "/?saml=failed"
    }));
    add_cross_site_cookie(&mut response, STATE_COOKIE, "", 0);
    if let Some(receipt) = receipt {
        add_cookie(&mut response, SESSION_COOKIE, &receipt, RECEIPT_SECONDS);
    } else if let Some(audit) = state.audit {
        audit
            .record(
                AuditAction::Login,
                None,
                &Method::POST,
                ACS,
                StatusCode::UNAUTHORIZED,
            )
            .await;
    }
    response
}

async fn session(State(state): State<WsState>, headers: HeaderMap) -> Response {
    let Some(saml) = state.saml.as_ref() else {
        return private_response(StatusCode::NOT_FOUND);
    };
    redeem(
        &state,
        &headers,
        &saml.console_origin,
        &saml.receipts,
        SESSION_COOKIE,
        SESSION,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn saml_assertion_replay_state_survives_reopening() {
        let path =
            std::env::temp_dir().join(format!("saml-replay-{}.sqlite", uuid::Uuid::new_v4()));
        let pool = Saml::open_replay(&path).await.unwrap();
        assert!(reserve_assertion(&pool, "idp", "_first", 100, 200)
            .await
            .unwrap());
        pool.close().await;
        let pool = Saml::open_replay(&path).await.unwrap();
        assert!(!reserve_assertion(&pool, "idp", "_first", 199, 200)
            .await
            .unwrap());
        assert!(reserve_assertion(&pool, "idp", "_second", 200, 300)
            .await
            .unwrap());
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM console_saml_replay")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1);
        pool.close().await;
        std::fs::remove_file(path).unwrap();
    }
}
