use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;

use crate::auth::Claims;
use crate::ws::WsState;

pub(crate) const COLLECTION: &str = "/api/v1/tenants";
const DETAIL: &str = "/api/v1/tenants/:id";
const MEMBERS: &str = "/api/v1/tenants/:id/members";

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
}

pub struct Tenancy {
    platform: HashSet<String>,
    db: SqlitePool,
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
        Ok(Self { platform, db })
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
        .layer(DefaultBodyLimit::max(8 * 1024))
}

pub(crate) fn is_tenant_route(matched: &str) -> bool {
    matches!(matched, COLLECTION | DETAIL | MEMBERS)
}

pub(crate) fn metric_path(path: &str) -> Option<&'static str> {
    if path == COLLECTION {
        return Some(COLLECTION);
    }
    let rest = path.strip_prefix("/api/v1/tenants/")?;
    Some(if rest.ends_with("/members") {
        MEMBERS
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
