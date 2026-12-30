use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Extension, Json, Router};
use chrono::{DateTime, Utc};
use pbx_acd::rate_deck::{Rate, RateDeck};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqlitePool;

use super::{
    denied, error, not_found, platform_permission, respond, storage_error, unavailable, valid_id,
    Tenancy,
};
use crate::{auth::Claims, ws::WsState};

pub(super) const DECK: &str = "/api/v1/tenants/:id/rate-decks/:carrier";
pub(super) const QUOTE: &str = "/api/v1/tenants/:id/rate-decks/:carrier/quote";
pub(super) const MAX_RATES: usize = 4096;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Deck {
    pub(super) rates: Vec<Rate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Quote {
    number: String,
    currency: String,
    at: DateTime<Utc>,
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_tenant_rate_decks (
        tenant_id TEXT NOT NULL REFERENCES console_tenants(id), carrier_id TEXT NOT NULL,
        deck_json TEXT NOT NULL, PRIMARY KEY (tenant_id, carrier_id))",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) fn routes() -> Router<WsState> {
    Router::new()
        .route(DECK, get(read).put(replace))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .merge(
            Router::new()
                .route(QUOTE, post(quote))
                .layer(DefaultBodyLimit::max(8 * 1024)),
        )
}

fn invalid() -> Response {
    error(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Invalid rate deck. Check prefixes, currencies, and effective dates.",
    )
}

async fn load(
    tenancy: &Tenancy,
    claims: &Claims,
    tenant: &str,
    carrier: &str,
) -> Result<Deck, Response> {
    if !valid_id(tenant) || !valid_id(carrier) {
        return Err(not_found());
    }
    let platform = tenancy.is_platform(claims);
    if platform && !claims.allows("config:read") {
        return Err(denied());
    }
    let data: Option<String> = sqlx::query_scalar("SELECT deck_json FROM console_tenant_rate_decks AS d
        WHERE d.tenant_id = ? AND d.carrier_id = ?
        AND (? OR EXISTS (SELECT 1 FROM console_tenant_members m WHERE m.tenant_id = d.tenant_id AND m.subject = ?))")
        .bind(tenant).bind(carrier).bind(platform).bind(&claims.sub)
        .fetch_optional(&tenancy.db).await.map_err(storage_error)?;
    serde_json::from_str(&data.ok_or_else(not_found)?).map_err(|_| bad_stored_deck())
}

fn bad_stored_deck() -> Response {
    error(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Stored rate deck is unavailable.",
    )
}

async fn read(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((id, carrier)): Path<(String, String)>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    match load(&tenancy, &claims, &id, &carrier).await {
        Ok(deck) => respond(StatusCode::OK, json!(deck)),
        Err(response) => response,
    }
}

async fn replace(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((id, carrier)): Path<(String, String)>,
    Json(input): Json<Deck>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !platform_permission(&tenancy, &claims, "config:write") {
        return denied();
    }
    if !valid_id(&id) || !valid_id(&carrier) {
        return not_found();
    }
    if input.rates.len() > MAX_RATES || RateDeck::new(input.rates.iter().cloned()).is_err() {
        return invalid();
    }
    let Ok(value) = serde_json::to_string(&input) else {
        return bad_stored_deck();
    };
    let result = sqlx::query(
        "INSERT INTO console_tenant_rate_decks (tenant_id, carrier_id, deck_json)
        SELECT id, ?, ? FROM console_tenants WHERE id = ?
        ON CONFLICT (tenant_id, carrier_id) DO UPDATE SET deck_json = excluded.deck_json",
    )
    .bind(&carrier)
    .bind(value)
    .bind(&id)
    .execute(&tenancy.db)
    .await;
    match result {
        Ok(result) if result.rows_affected() == 1 => respond(
            StatusCode::OK,
            json!({"carrier": carrier, "rates": input.rates.len()}),
        ),
        Ok(_) => not_found(),
        Err(err) => storage_error(err),
    }
}

async fn quote(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path((id, carrier)): Path<(String, String)>,
    Json(input): Json<Quote>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    let deck = match load(&tenancy, &claims, &id, &carrier).await {
        Ok(deck) => deck,
        Err(response) => return response,
    };
    let Ok(deck) = RateDeck::new(deck.rates) else {
        return bad_stored_deck();
    };
    match deck.lookup(&input.number, &input.currency, input.at) {
        Ok(rate) => respond(StatusCode::OK, json!({"rate": rate})),
        Err(_) => error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid phone number or currency code.",
        ),
    }
}
