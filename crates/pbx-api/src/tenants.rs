use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path as FsPath, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use std::time::SystemTime;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use pbx_core::model::{ContactBinding, Transport};
use pbx_voicemail::{VoicemailError, VoicemailStore};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::auth::Claims;
use crate::ws::WsState;

mod billing_api;
mod margin;
mod postpaid;
mod prepaid;
mod rates;
mod routing;
pub use margin::{
    BilledDuration, MarginLine, MarginReport, MarginStatus, MarginTotals, WholesaleCostBasis,
    WholesaleCostError,
};
pub use postpaid::{
    PostpaidCredit, PostpaidError, PostpaidInvoice, PostpaidInvoiceItem, PostpaidPolicy,
    PostpaidTotals,
};
pub use prepaid::{prepaid_charge_micros, PrepaidBalance, PrepaidError, PrepaidQuote};

pub(crate) const COLLECTION: &str = "/api/v1/tenants";
const DETAIL: &str = "/api/v1/tenants/:id";
const MEMBERS: &str = "/api/v1/tenants/:id/members";
const CDRS: &str = "/api/v1/tenants/:id/cdrs";
const MESSAGES: &str = "/api/v1/tenants/:id/voicemail/:mailbox/messages";
const RECORDING: &str = "/api/v1/tenants/:id/voicemail/:mailbox/messages/:message/recording";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenancyConfig {
    pub state_path: PathBuf,
    pub platform_subjects: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TenancyConfigError {
    #[error("tenant mode requires a persistent SQLite path and a nonempty list of distinct platform subjects")]
    Invalid,
    #[error("tenant database unavailable: {0}")]
    Database(#[from] sqlx::Error),
    #[error("invalid stored tenant registration")]
    Registration,
    #[error("invalid stored tenant routing profile or rate deck")]
    RoutingProfile,
}

#[derive(Debug, Serialize)]
pub struct TenantCdr {
    pub id: String,
    pub call_id: String,
    pub source: String,
    pub destination: String,
    pub started_ms: i64,
    pub answered_ms: Option<i64>,
    pub ended_ms: i64,
}

pub struct Tenancy {
    platform: HashSet<String>,
    db: SqlitePool,
    state_path: PathBuf,
    voicemail: RwLock<HashMap<String, Arc<VoicemailStore>>>,
}

impl Tenancy {
    pub async fn open(config: &TenancyConfig) -> Result<Self, TenancyConfigError> {
        let platform: HashSet<_> = config.platform_subjects.iter().cloned().collect();
        if platform.is_empty()
            || platform.len() != config.platform_subjects.len()
            || platform.iter().any(|subject| !valid_subject(subject))
            || config.state_path.as_os_str().is_empty()
            || config.state_path == FsPath::new(":memory:")
        {
            return Err(TenancyConfigError::Invalid);
        }
        let options = SqliteConnectOptions::new()
            .filename(&config.state_path)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(Duration::from_secs(3));
        let db = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await?;
        sqlx::query("CREATE TABLE IF NOT EXISTS console_tenants (id TEXT PRIMARY KEY NOT NULL, name TEXT NOT NULL)")
            .execute(&db).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS console_tenant_members (
            tenant_id TEXT NOT NULL REFERENCES console_tenants(id), subject TEXT NOT NULL,
            role TEXT NOT NULL CHECK (role IN ('admin', 'viewer')), PRIMARY KEY (tenant_id, subject)
        )",
        )
        .execute(&db)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS console_tenant_members_by_subject ON console_tenant_members(subject)")
            .execute(&db).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS console_tenant_cdrs (
            tenant_id TEXT NOT NULL REFERENCES console_tenants(id), id TEXT NOT NULL,
            call_id TEXT NOT NULL, source TEXT NOT NULL, destination TEXT NOT NULL,
            started_ms INTEGER NOT NULL, answered_ms INTEGER, ended_ms INTEGER NOT NULL,
            PRIMARY KEY (tenant_id, id))",
        )
        .execute(&db)
        .await?;
        sqlx::query("CREATE INDEX IF NOT EXISTS console_tenant_cdrs_by_end ON console_tenant_cdrs (tenant_id, ended_ms DESC, id DESC)")
            .execute(&db).await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS console_tenant_registrations (
            tenant_id TEXT NOT NULL REFERENCES console_tenants(id), listener TEXT NOT NULL,
            aor TEXT NOT NULL, bindings TEXT NOT NULL, PRIMARY KEY (tenant_id, listener, aor))",
        )
        .execute(&db)
        .await?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS console_tenant_interrupted_calls (
            tenant_id TEXT NOT NULL, id TEXT NOT NULL, PRIMARY KEY (tenant_id, id),
            FOREIGN KEY (tenant_id, id) REFERENCES console_tenant_cdrs (tenant_id, id))",
        )
        .execute(&db)
        .await?;
        rates::migrate(&db).await?;
        routing::migrate(&db).await?;
        prepaid::migrate(&db).await?;
        postpaid::migrate(&db).await?;
        margin::migrate(&db).await?;
        Ok(Self {
            platform,
            db,
            state_path: config.state_path.clone(),
            voicemail: RwLock::default(),
        })
    }

    /// Hold an exclusive writer lock before recovering prior-process SIP state.
    pub fn lock_sip_writer(&self) -> std::io::Result<std::fs::File> {
        let path = self.state_path.canonicalize()?;
        let mut lock_path = path.into_os_string();
        lock_path.push(".sip.lock");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path)?;
        lock.try_lock().map_err(std::io::Error::from)?;
        Ok(lock)
    }

    /// `tenant_id` must come from the trusted producer, never from a SIP header.
    pub async fn save_cdr(
        &self,
        tenant_id: &str,
        cdr: &TenantCdr,
    ) -> Result<(), TenancyConfigError> {
        sqlx::query(
            "INSERT INTO console_tenant_cdrs
            (tenant_id, id, call_id, source, destination, started_ms, answered_ms, ended_ms)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(tenant_id, id) DO UPDATE SET
            answered_ms = excluded.answered_ms, ended_ms = excluded.ended_ms
            WHERE console_tenant_cdrs.ended_ms = 0",
        )
        .bind(tenant_id)
        .bind(&cdr.id)
        .bind(&cdr.call_id)
        .bind(&cdr.source)
        .bind(&cdr.destination)
        .bind(cdr.started_ms)
        .bind(cdr.answered_ms)
        .bind(cdr.ended_ms)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Finalize the scope's unfinished calls without restoring their transport or media.
    pub async fn recover_calls(&self, tenant: &str, now_ms: i64) -> Result<(), TenancyConfigError> {
        let mut tx = self.db.begin().await?;
        sqlx::query(
            "INSERT OR IGNORE INTO console_tenant_interrupted_calls (tenant_id, id)
            SELECT tenant_id, id FROM console_tenant_cdrs WHERE tenant_id = ? AND ended_ms = 0",
        )
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE console_tenant_cdrs SET ended_ms = MAX(1, ?, started_ms, COALESCE(answered_ms, 0))
            WHERE tenant_id = ? AND ended_ms = 0")
            .bind(now_ms).bind(tenant).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn save_udp_registrations(
        &self,
        tenant: &str,
        listener: SocketAddr,
        aor: &str,
        bindings: &[ContactBinding],
    ) -> Result<(), TenancyConfigError> {
        let listener = listener.to_string();
        let udp: Vec<_> = bindings
            .iter()
            .filter(|binding| binding.transport == Transport::Udp && binding.aor == aor)
            .map(|binding| {
                (
                    &binding.contact,
                    binding.source,
                    binding.expires,
                    binding.registered_at,
                )
            })
            .collect();
        if udp.is_empty() {
            sqlx::query("DELETE FROM console_tenant_registrations WHERE tenant_id = ? AND listener = ? AND aor = ?")
                .bind(tenant).bind(&listener).bind(aor).execute(&self.db).await?;
        } else {
            let data = serde_json::to_string(&udp).map_err(|_| TenancyConfigError::Registration)?;
            sqlx::query("INSERT INTO console_tenant_registrations (tenant_id, listener, aor, bindings) VALUES (?, ?, ?, ?)
                ON CONFLICT(tenant_id, listener, aor) DO UPDATE SET bindings = excluded.bindings")
                .bind(tenant).bind(&listener).bind(aor).bind(data).execute(&self.db).await?;
        }
        Ok(())
    }

    pub async fn udp_registrations(
        &self,
        tenant: &str,
        listener: SocketAddr,
    ) -> Result<Vec<ContactBinding>, TenancyConfigError> {
        let rows = sqlx::query_as::<_, (String, String)>("SELECT aor, bindings FROM console_tenant_registrations WHERE tenant_id = ? AND listener = ?")
            .bind(tenant).bind(listener.to_string()).fetch_all(&self.db).await?;
        let mut bindings = Vec::new();
        for (aor, data) in rows {
            let udp: Vec<(String, SocketAddr, u32, SystemTime)> =
                serde_json::from_str(&data).map_err(|_| TenancyConfigError::Registration)?;
            bindings.extend(udp.into_iter().filter_map(
                |(contact, source, expires, registered_at)| {
                    let end = registered_at.checked_add(Duration::from_secs(u64::from(expires)))?;
                    (registered_at <= SystemTime::now() && end > SystemTime::now()).then(|| {
                        ContactBinding {
                            aor: aor.clone(),
                            contact,
                            source,
                            expires,
                            registered_at,
                            transport: Transport::Udp,
                        }
                    })
                },
            ));
        }
        Ok(bindings)
    }

    pub async fn contains_tenant(&self, id: &str) -> Result<bool, TenancyConfigError> {
        if !valid_id(id) {
            return Ok(false);
        }
        let found: Option<i64> = sqlx::query_scalar("SELECT 1 FROM console_tenants WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.db)
            .await?;
        Ok(found.is_some())
    }

    pub async fn bind_voicemail(
        &self,
        id: &str,
        store: Arc<VoicemailStore>,
    ) -> Result<(), TenancyConfigError> {
        if !self.contains_tenant(id).await? {
            return Err(TenancyConfigError::Invalid);
        }
        let mut stores = self
            .voicemail
            .write()
            .map_err(|_| TenancyConfigError::Invalid)?;
        if stores.contains_key(id) || stores.values().any(|bound| bound.root() == store.root()) {
            return Err(TenancyConfigError::Invalid);
        }
        stores.insert(id.to_owned(), store);
        Ok(())
    }

    pub(crate) fn is_platform(&self, claims: &Claims) -> bool {
        claims.role.is_some() && self.platform.contains(&claims.sub)
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TenantRole {
    Admin,
    Viewer,
}

impl TenantRole {
    fn token(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Viewer => "viewer",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rename {
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assign {
    subject: String,
    role: TenantRole,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Revoke {
    subject: String,
}

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route(COLLECTION, get(list).post(create))
        .route(DETAIL, get(detail).patch(rename))
        .route(MEMBERS, get(members).put(assign).delete(revoke))
        .route(CDRS, get(cdrs))
        .route(MESSAGES, get(voicemail_messages))
        .route(RECORDING, get(voicemail_recording))
        .layer(DefaultBodyLimit::max(8 * 1024))
        .merge(billing_api::routes())
        .merge(rates::routes())
        .merge(routing::routes())
}

pub(crate) fn is_tenant_route(matched: &str) -> bool {
    matches!(
        matched,
        COLLECTION
            | DETAIL
            | MEMBERS
            | CDRS
            | MESSAGES
            | RECORDING
            | billing_api::BALANCE
            | billing_api::CDRS
            | rates::DECK
            | rates::QUOTE
            | routing::PROFILE
            | routing::PREVIEW
    )
}

pub(crate) fn metric_path(path: &str) -> Option<&'static str> {
    if path == COLLECTION {
        return Some(COLLECTION);
    }
    let rest = path.strip_prefix("/api/v1/tenants/")?;
    if let Some((_, profile_path)) = rest.split_once("/routing-profiles/") {
        return Some(if profile_path.ends_with("/preview") {
            routing::PREVIEW
        } else {
            routing::PROFILE
        });
    }
    if let Some((_, carrier_path)) = rest.split_once("/rate-decks/") {
        return Some(if carrier_path.ends_with("/quote") {
            rates::QUOTE
        } else {
            rates::DECK
        });
    }
    Some(if rest.ends_with("/billing/balance") {
        billing_api::BALANCE
    } else if rest.ends_with("/billing/cdrs") {
        billing_api::CDRS
    } else if rest.ends_with("/members") {
        MEMBERS
    } else if rest.ends_with("/cdrs") {
        CDRS
    } else if rest.contains("/voicemail/") && rest.ends_with("/recording") {
        RECORDING
    } else if rest.contains("/voicemail/") && rest.ends_with("/messages") {
        MESSAGES
    } else {
        DETAIL
    })
}

fn valid_id(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && !id.starts_with('-')
        && !id.ends_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 120 && !name.chars().any(char::is_control)
}

fn valid_subject(subject: &str) -> bool {
    !subject.is_empty()
        && subject.len() <= 128
        && subject.trim() == subject
        && !subject.chars().any(char::is_control)
        && !subject.starts_with("api-key:")
}

fn tenant_json(id: String, name: String, role: Option<String>, can_edit: bool) -> Value {
    json!({"id": id, "name": name, "role": role, "can_edit": can_edit})
}

async fn list(State(state): State<WsState>, Extension(claims): Extension<Claims>) -> Response {
    let Some(tenancy) = state.tenancy else {
        return respond(
            StatusCode::OK,
            json!({ "enabled": false, "scope": "platform", "can_manage": false, "tenants": [] }),
        );
    };
    let platform = tenancy.is_platform(&claims);
    let write = platform && claims.allows("config:write");
    let tenants = if platform {
        if !claims.allows("config:read") {
            return respond(
                StatusCode::OK,
                json!({ "enabled": true, "scope": "platform", "can_manage": write, "tenants": [] }),
            );
        }
        sqlx::query_as::<_, (String, String)>("SELECT id, name FROM console_tenants ORDER BY id")
            .fetch_all(&tenancy.db)
            .await
            .map(|rows| {
                rows.into_iter()
                    .map(|(id, name)| tenant_json(id, name, None, write))
                    .collect::<Vec<_>>()
            })
    } else {
        sqlx::query_as::<_, (String, String, String)>(
            "SELECT t.id, t.name, m.role FROM console_tenants t
            JOIN console_tenant_members m ON m.tenant_id = t.id WHERE m.subject = ? ORDER BY t.id",
        )
        .bind(&claims.sub)
        .fetch_all(&tenancy.db)
        .await
        .map(|rows| {
            rows.into_iter()
                .map(|(id, name, role)| {
                    let write = role == "admin";
                    tenant_json(id, name, Some(role), write)
                })
                .collect::<Vec<_>>()
        })
    };
    match tenants {
        Ok(tenants) => respond(
            StatusCode::OK,
            json!({"enabled": true,
            "scope": if platform { "platform" } else { "tenant" }, "can_manage": write, "tenants": tenants}),
        ),
        Err(err) => storage_error(err),
    }
}

async fn create(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Json(input): Json<Create>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:write") {
        return denied();
    }
    let name = input.name.trim();
    if !valid_id(&input.id) || !valid_name(name) {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a lowercase tenant ID and a nonempty display name.",
        );
    }
    match sqlx::query("INSERT INTO console_tenants (id, name) VALUES (?, ?) ON CONFLICT DO NOTHING")
        .bind(&input.id)
        .bind(name)
        .execute(&tenancy.db)
        .await
    {
        Ok(result) if result.rows_affected() == 1 => respond(
            StatusCode::CREATED,
            tenant_json(input.id, name.to_owned(), None, true),
        ),
        Ok(_) => error(StatusCode::CONFLICT, "That tenant ID already exists."),
        Err(err) => storage_error(err),
    }
}

async fn detail(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !valid_id(&id) {
        return not_found();
    }
    let platform = tenancy.is_platform(&claims);
    let tenant = if platform {
        if !claims.allows("config:read") {
            return denied();
        }
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT name, NULL FROM console_tenants WHERE id = ?",
        )
        .bind(&id)
        .fetch_optional(&tenancy.db)
        .await
    } else {
        sqlx::query_as::<_, (String, Option<String>)>(
            "SELECT t.name, m.role FROM console_tenants t
            JOIN console_tenant_members m ON m.tenant_id = t.id WHERE t.id = ? AND m.subject = ?",
        )
        .bind(&id)
        .bind(&claims.sub)
        .fetch_optional(&tenancy.db)
        .await
    };
    match tenant {
        Ok(Some((name, role))) => {
            let write = if platform {
                claims.allows("config:write")
            } else {
                role.as_deref() == Some("admin")
            };
            respond(StatusCode::OK, tenant_json(id, name, role, write))
        }
        Ok(None) => not_found(),
        Err(err) => storage_error(err),
    }
}

async fn cdrs(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !valid_id(&id) {
        return not_found();
    }
    if !claims.allows("cdrs:read") {
        return denied();
    }
    let result = async {
        let mut tx = tenancy.db.begin().await?;
        let visible: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM console_tenants t WHERE t.id = ?
            AND (? OR EXISTS (SELECT 1 FROM console_tenant_members m
                WHERE m.tenant_id = t.id AND m.subject = ?))",
        )
        .bind(&id)
        .bind(tenancy.is_platform(&claims))
        .bind(&claims.sub)
        .fetch_optional(&mut *tx)
        .await?;
        if visible.is_none() {
            return Ok(None);
        }
        let rows = sqlx::query_as::<_, (String, String, String, String, i64, Option<i64>, i64, bool)>(
            "SELECT c.id, c.call_id, c.source, c.destination, c.started_ms, c.answered_ms, c.ended_ms,
             i.id IS NOT NULL FROM console_tenant_cdrs c LEFT JOIN console_tenant_interrupted_calls i
             ON i.tenant_id = c.tenant_id AND i.id = c.id WHERE c.tenant_id = ? AND c.ended_ms > 0
             ORDER BY c.ended_ms DESC, c.id DESC LIMIT 100",
        )
        .bind(&id)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let records: Vec<_> = rows
            .into_iter()
            .map(
                |(id, call_id, source, destination, started_ms, answered_ms, ended_ms, interrupted)| json!({
                    "id": id, "call_id": call_id, "source": source, "destination": destination,
                    "started_ms": started_ms, "answered_ms": answered_ms, "ended_ms": ended_ms,
                    "interrupted": interrupted,
                }),
            )
            .collect();
        Ok(Some(records))
    }
    .await;
    match result {
        Ok(Some(records)) => respond(StatusCode::OK, json!({"cdrs": records})),
        Ok(None) => not_found(),
        Err(err) => storage_error(err),
    }
}

async fn voicemail_store(
    state: &WsState,
    claims: &Claims,
    id: &str,
) -> Result<Arc<VoicemailStore>, Response> {
    let tenancy = state.tenancy.as_ref().ok_or_else(unavailable)?;
    if !valid_id(id) {
        return Err(not_found());
    }
    if !claims.allows("voicemail:read") {
        return Err(denied());
    }
    if !tenancy.is_platform(claims) {
        let member: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM console_tenant_members WHERE tenant_id = ? AND subject = ?",
        )
        .bind(id)
        .bind(&claims.sub)
        .fetch_optional(&tenancy.db)
        .await
        .map_err(storage_error)?;
        if member.is_none() {
            return Err(not_found());
        }
    }
    tenancy
        .voicemail
        .read()
        .map_err(|_| unavailable())?
        .get(id)
        .cloned()
        .ok_or_else(not_found)
}

fn voicemail_failure(err: VoicemailError) -> Response {
    match err {
        VoicemailError::NotFound(_) => not_found(),
        _ => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Tenant voicemail unavailable.",
        ),
    }
}

async fn voicemail_messages(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((id, mailbox)): Path<(String, String)>,
) -> Response {
    let store = match voicemail_store(&state, &claims, &id).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    if pbx_voicemail::store::validate_mailbox_id(&mailbox).is_err() {
        return not_found();
    }
    match store.messages(&mailbox, false) {
        Ok(mut messages) => {
            messages.truncate(100);
            respond(StatusCode::OK, json!({"messages": messages}))
        }
        Err(err) => voicemail_failure(err),
    }
}

async fn voicemail_recording(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((id, mailbox, message)): Path<(String, String, String)>,
) -> Response {
    let store = match voicemail_store(&state, &claims, &id).await {
        Ok(store) => store,
        Err(response) => return response,
    };
    let Ok(message) = uuid::Uuid::parse_str(&message) else {
        return not_found();
    };
    if pbx_voicemail::store::validate_mailbox_id(&mailbox).is_err() {
        return not_found();
    }
    match store.message(&mailbox, message) {
        Ok(entry) if !entry.deleted => {}
        Ok(_) => return not_found(),
        Err(err) => return voicemail_failure(err),
    }
    match store.recording(&mailbox, message) {
        Ok(wav) => (
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::CONTENT_TYPE, "audio/wav"),
            ],
            wav,
        )
            .into_response(),
        Err(err) => voicemail_failure(err),
    }
}

async fn rename(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(input): Json<Rename>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !valid_id(&id) {
        return not_found();
    }
    let platform = tenancy.is_platform(&claims);
    if platform && !claims.allows("config:write") {
        return denied();
    }
    let name = input.name.trim();
    if !valid_name(name) {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use a nonempty display name of up to 120 bytes.",
        );
    }
    let result = if platform {
        sqlx::query("UPDATE console_tenants SET name = ? WHERE id = ?")
            .bind(name)
            .bind(&id)
            .execute(&tenancy.db)
            .await
    } else {
        sqlx::query("UPDATE console_tenants SET name = ? WHERE id = ? AND EXISTS (
            SELECT 1 FROM console_tenant_members WHERE tenant_id = ? AND subject = ? AND role = 'admin')")
            .bind(name).bind(&id).bind(&id).bind(&claims.sub).execute(&tenancy.db).await
    };
    match result {
        Ok(result) if result.rows_affected() == 1 => {
            respond(StatusCode::OK, json!({"id": id, "name": name}))
        }
        Ok(_) if !platform => match sqlx::query_scalar::<_, String>(
            "SELECT role FROM console_tenant_members WHERE tenant_id = ? AND subject = ?",
        )
        .bind(&id)
        .bind(&claims.sub)
        .fetch_optional(&tenancy.db)
        .await
        {
            Ok(Some(_)) => denied(),
            Ok(None) => not_found(),
            Err(err) => storage_error(err),
        },
        Ok(_) => not_found(),
        Err(err) => storage_error(err),
    }
}

async fn members(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:read") {
        return denied();
    }
    match sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT m.subject, m.role FROM console_tenants t
        LEFT JOIN console_tenant_members m ON m.tenant_id = t.id WHERE t.id = ? ORDER BY m.subject",
    )
    .bind(id)
    .fetch_all(&tenancy.db)
    .await
    {
        Ok(rows) if rows.is_empty() => not_found(),
        Ok(rows) => respond(
            StatusCode::OK,
            json!({"members": rows.into_iter().filter_map(|(subject, role)| {
            Some(json!({"subject": subject?, "role": role?}))
        }).collect::<Vec<_>>() }),
        ),
        Err(err) => storage_error(err),
    }
}

async fn assign(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(input): Json<Assign>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:write") {
        return denied();
    }
    if !valid_subject(&input.subject) || tenancy.platform.contains(&input.subject) {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Use an authenticated console subject that is not a platform account.",
        );
    }
    let role = input.role.token();
    match sqlx::query(
        "INSERT INTO console_tenant_members (tenant_id, subject, role)
        SELECT id, ?, ? FROM console_tenants WHERE id = ?
        ON CONFLICT (tenant_id, subject) DO UPDATE SET role = excluded.role",
    )
    .bind(&input.subject)
    .bind(role)
    .bind(id)
    .execute(&tenancy.db)
    .await
    {
        Ok(result) if result.rows_affected() == 1 => respond(
            StatusCode::OK,
            json!({"subject": input.subject, "role": role}),
        ),
        Ok(_) => not_found(),
        Err(err) => storage_error(err),
    }
}

async fn revoke(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Json(input): Json<Revoke>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:write") {
        return denied();
    }
    if !valid_subject(&input.subject) {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid console subject.");
    }
    match sqlx::query("DELETE FROM console_tenant_members WHERE tenant_id = ? AND subject = ?")
        .bind(id)
        .bind(input.subject)
        .execute(&tenancy.db)
        .await
    {
        Ok(result) if result.rows_affected() == 1 => {
            respond(StatusCode::OK, json!({"removed": true}))
        }
        Ok(_) => not_found(),
        Err(err) => storage_error(err),
    }
}

fn platform_permission(tenancy: &Tenancy, claims: &Claims, permission: &str) -> bool {
    tenancy.is_platform(claims) && claims.allows(permission)
}

fn respond(status: StatusCode, body: Value) -> Response {
    (status, [(header::CACHE_CONTROL, "no-store")], Json(body)).into_response()
}
fn error(status: StatusCode, message: &str) -> Response {
    respond(status, json!({"error": message}))
}
fn unavailable() -> Response {
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "Tenant mode is not configured.",
    )
}
fn denied() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "This account cannot change this tenant or its members.",
    )
}
fn not_found() -> Response {
    error(StatusCode::NOT_FOUND, "Tenant or membership not found.")
}
fn storage_error(err: sqlx::Error) -> Response {
    tracing::warn!(%err, "tenant database operation failed");
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Tenant database unavailable.",
    )
}
