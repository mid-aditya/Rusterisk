use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use pbx_acd::rate_deck::RateDeck;
use pbx_acd::wholesale_routing::{
    CarrierRoute, HeaderEdit, NumberRewrite, RoutingError, RoutingProfile,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{Sqlite, SqlitePool, Transaction};

use super::{
    denied, error, not_found, platform_permission, rates::Deck, respond, storage_error,
    unavailable, valid_id, Tenancy, TenancyConfigError,
};
use crate::{auth::Claims, ws::WsState};

pub(super) const PROFILE: &str = "/api/v1/tenants/:id/routing-profiles/:profile";
pub(super) const PREVIEW: &str = "/api/v1/tenants/:id/routing-profiles/:profile/preview";
const MAX_CARRIERS: usize = 8;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    currency: String,
    carriers: Vec<Carrier>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Carrier {
    id: String,
    priority: u32,
    rewrite: Option<Rewrite>,
    #[serde(default)]
    headers: Vec<Edit>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rewrite {
    prefix: String,
    replacement: String,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Edit {
    Set { name: String, value: String },
    Remove { name: String },
}

impl From<&Edit> for HeaderEdit {
    fn from(edit: &Edit) -> Self {
        match edit {
            Edit::Set { name, value } => Self::Set {
                name: name.clone(),
                value: value.clone(),
            },
            Edit::Remove { name } => Self::Remove { name: name.clone() },
        }
    }
}

impl From<&HeaderEdit> for Edit {
    fn from(edit: &HeaderEdit) -> Self {
        match edit {
            HeaderEdit::Set { name, value } => Self::Set {
                name: name.clone(),
                value: value.clone(),
            },
            HeaderEdit::Remove { name } => Self::Remove { name: name.clone() },
        }
    }
}

impl Carrier {
    fn route(&self, deck: RateDeck) -> Result<CarrierRoute, RoutingError> {
        let rewrite = self
            .rewrite
            .as_ref()
            .map(|rewrite| NumberRewrite::new(&rewrite.prefix, &rewrite.replacement))
            .transpose()?;
        Ok(CarrierRoute {
            id: self.id.clone(),
            priority: self.priority,
            deck,
            rewrite,
            headers: self.headers.iter().map(HeaderEdit::from).collect(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Preview {
    number: String,
    at: DateTime<Utc>,
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_tenant_routing_profiles (
        tenant_id TEXT NOT NULL REFERENCES console_tenants(id), profile_id TEXT NOT NULL,
        profile_json TEXT NOT NULL, PRIMARY KEY (tenant_id, profile_id))",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) fn routes() -> Router<WsState> {
    Router::new()
        .route(PROFILE, get(read).put(replace))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .merge(
            Router::new()
                .route(PREVIEW, post(preview))
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
}

fn stored_error() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Stored routing profile or rate deck is unavailable.",
    )
}

fn invalid_profile() -> Response {
    error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid routing profile. Check the currency, carrier keys, number rewrites, and routing headers.")
}

async fn load(
    tx: &mut Transaction<'_, Sqlite>,
    tenancy: &Tenancy,
    claims: &Claims,
    tenant: &str,
    profile: &str,
) -> Result<Profile, Response> {
    if !valid_id(tenant) || !valid_id(profile) {
        return Err(not_found());
    }
    let platform = tenancy.is_platform(claims);
    if platform && !claims.allows("config:read") {
        return Err(denied());
    }
    let raw: Option<String> = sqlx::query_scalar("SELECT profile_json FROM console_tenant_routing_profiles p
        WHERE p.tenant_id = ? AND p.profile_id = ? AND (? OR EXISTS (
            SELECT 1 FROM console_tenant_members m WHERE m.tenant_id = p.tenant_id AND m.subject = ?))")
        .bind(tenant).bind(profile).bind(platform).bind(&claims.sub)
        .fetch_optional(&mut **tx).await.map_err(storage_error)?;
    serde_json::from_str(&raw.ok_or_else(not_found)?).map_err(|_| stored_error())
}

async fn read(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((tenant, profile)): Path<(String, String)>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    let mut tx = match tenancy.db.begin().await {
        Ok(tx) => tx,
        Err(err) => return storage_error(err),
    };
    match load(&mut tx, &tenancy, &claims, &tenant, &profile).await {
        Ok(value) => respond(StatusCode::OK, json!(value)),
        Err(response) => response,
    }
}

async fn replace(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((tenant, profile)): Path<(String, String)>,
    Json(input): Json<Profile>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:write") {
        return denied();
    }
    if !valid_id(&tenant) || !valid_id(&profile) {
        return not_found();
    }
    if !(1..=MAX_CARRIERS).contains(&input.carriers.len())
        || input
            .carriers
            .iter()
            .any(|carrier| carrier.headers.len() > 16)
    {
        return invalid_profile();
    }
    let validation = input
        .carriers
        .iter()
        .map(|carrier| carrier.route(RateDeck::default()))
        .collect::<Result<Vec<_>, _>>()
        .and_then(|routes| RoutingProfile::new(&input.currency, routes));
    if validation.is_err() {
        return invalid_profile();
    }
    let carriers: Vec<_> = input.carriers.iter().map(|carrier| &carrier.id).collect();
    let Ok(payload) = serde_json::to_string(&input) else {
        return stored_error();
    };
    let result = sqlx::query("INSERT INTO console_tenant_routing_profiles (tenant_id, profile_id, profile_json)
        SELECT id, ?, ? FROM console_tenants t WHERE id = ? AND NOT EXISTS (
            SELECT 1 FROM json_each(?) j WHERE NOT EXISTS (
                SELECT 1 FROM console_tenant_rate_decks d WHERE d.tenant_id = t.id AND d.carrier_id = j.value
            )
        ) ON CONFLICT (tenant_id, profile_id) DO UPDATE SET profile_json = excluded.profile_json")
        .bind(&profile).bind(payload).bind(&tenant).bind(json!(carriers).to_string()).execute(&tenancy.db).await;
    match result {
        Ok(result) if result.rows_affected() == 1 => {
            respond(StatusCode::OK, json!({"profile": profile}))
        }
        Ok(_) => match tenancy.contains_tenant(&tenant).await {
            Ok(false) => not_found(),
            Ok(true) => error(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Every carrier must have a rate deck in this tenant.",
            ),
            Err(_) => stored_error(),
        },
        Err(err) => storage_error(err),
    }
}

async fn preview(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((tenant, profile)): Path<(String, String)>,
    Json(input): Json<Preview>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    let mut tx = match tenancy.db.begin().await {
        Ok(tx) => tx,
        Err(err) => return storage_error(err),
    };
    let profile = match load(&mut tx, &tenancy, &claims, &tenant, &profile).await {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let profile = match compile(&mut tx, &tenant, profile).await {
        Ok(profile) => profile,
        Err(TenancyConfigError::Database(err)) => return storage_error(err),
        Err(_) => return stored_error(),
    };
    if let Err(err) = tx.commit().await {
        return storage_error(err);
    }
    let Ok(ranked) = profile.rank(&input.number, input.at) else {
        return error(StatusCode::UNPROCESSABLE_ENTITY, "Invalid dialed number.");
    };
    let candidates: Vec<_> = ranked.into_iter().map(|route| json!({
        "carrier": route.carrier, "outgoing_number": route.outgoing_number,
        "rate": route.rate, "headers": route.headers.iter().map(Edit::from).collect::<Vec<_>>(),
    })).collect();
    respond(StatusCode::OK, json!({"candidates": candidates}))
}

impl Tenancy {
    /// Resolve a trusted tenant/profile pair from server configuration, not a SIP header.
    pub async fn load_outbound_profile(
        &self,
        tenant: &str,
        profile: &str,
    ) -> Result<Option<RoutingProfile>, TenancyConfigError> {
        if !valid_id(tenant) || !valid_id(profile) {
            return Ok(None);
        }
        let mut tx = self.db.begin().await?;
        let raw: Option<String> = sqlx::query_scalar("SELECT profile_json FROM console_tenant_routing_profiles WHERE tenant_id = ? AND profile_id = ?")
            .bind(tenant).bind(profile).fetch_optional(&mut *tx).await?;
        let Some(raw) = raw else { return Ok(None) };
        let spec = serde_json::from_str(&raw).map_err(|_| TenancyConfigError::RoutingProfile)?;
        let profile = compile(&mut tx, tenant, spec).await?;
        tx.commit().await?;
        Ok(Some(profile))
    }
}

async fn compile(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    profile: Profile,
) -> Result<RoutingProfile, TenancyConfigError> {
    let mut routes = Vec::with_capacity(profile.carriers.len());
    for carrier in profile.carriers {
        let raw = sqlx::query_scalar::<_, String>("SELECT deck_json FROM console_tenant_rate_decks WHERE tenant_id = ? AND carrier_id = ?")
            .bind(tenant).bind(&carrier.id).fetch_optional(&mut **tx).await?
            .ok_or(TenancyConfigError::RoutingProfile)?;
        let deck: Deck =
            serde_json::from_str(&raw).map_err(|_| TenancyConfigError::RoutingProfile)?;
        let route = RateDeck::new(deck.rates)
            .map_err(RoutingError::from)
            .and_then(|deck| carrier.route(deck));
        routes.push(route.map_err(|_| TenancyConfigError::RoutingProfile)?);
    }
    RoutingProfile::new(&profile.currency, routes).map_err(|_| TenancyConfigError::RoutingProfile)
}
