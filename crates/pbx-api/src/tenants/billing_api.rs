use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Extension, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::{Sqlite, Transaction};
use uuid::Uuid;

use super::{
    denied, error, not_found, postpaid, prepaid, respond, storage_error, unavailable, valid_id,
    Tenancy,
};
use crate::{auth::Claims, ws::WsState};

pub(super) const BALANCE: &str = "/api/v1/tenants/:id/billing/balance";
pub(super) const CDRS: &str = "/api/v1/tenants/:id/billing/cdrs";

pub(super) fn routes() -> Router<WsState> {
    Router::new()
        .route(BALANCE, get(balance))
        .route(CDRS, get(cdrs))
}

async fn visible<'a>(
    tenancy: &'a Tenancy,
    claims: &Claims,
    tenant: &str,
) -> Result<Transaction<'a, Sqlite>, Response> {
    if !valid_id(tenant) {
        return Err(not_found());
    }
    if !claims.allows("billing:read") {
        return Err(denied());
    }
    let mut tx = tenancy.db.begin().await.map_err(storage_error)?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM console_tenants t WHERE t.id = ? AND (? OR EXISTS (
         SELECT 1 FROM console_tenant_members m WHERE m.tenant_id = t.id AND m.subject = ?)))",
    )
    .bind(tenant)
    .bind(tenancy.is_platform(claims))
    .bind(&claims.sub)
    .fetch_one(&mut *tx)
    .await
    .map_err(storage_error)?;
    if !exists {
        return Err(not_found());
    }
    Ok(tx)
}

fn confidential(body: Value) -> Response {
    let mut response = respond(StatusCode::OK, body);
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn balance(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    let mut tx = match visible(&tenancy, &claims, &id).await {
        Ok(tx) => tx,
        Err(response) => return response,
    };
    let prepaid = match prepaid::balance(&mut *tx, &id).await {
        Ok(balance) => balance,
        Err(err) => return storage_error(err),
    };
    let postpaid = match postpaid::account(&mut *tx, &id).await {
        Ok(balance) => balance,
        Err(err) => return balance_error(err),
    };
    let postpaid = match postpaid.map(|credit| {
        let exposure = credit.exposure_minor()?;
        Ok(json!({
            "currency": credit.currency, "minor_digits": credit.policy.minor_digits(),
            "tax_basis_points": credit.policy.tax_basis_points(), "limit_minor": credit.limit_minor.to_string(),
            "reserved_minor": credit.reserved_minor.to_string(), "unbilled_micros": credit.unbilled_micros.to_string(),
            "unbilled_minor": credit.unbilled_minor.to_string(), "unpaid_minor": credit.unpaid_minor.to_string(),
            "exposure_minor": exposure.to_string(), "available_minor": credit.limit_minor.saturating_sub(exposure).max(0).to_string(),
        }))
    }).transpose() {
        Ok(credit) => credit,
        Err(err) => return balance_error(err),
    };
    if let Err(err) = tx.commit().await {
        return storage_error(err);
    }
    confidential(json!({
        "prepaid": prepaid.map(|balance| json!({
            "currency": balance.currency, "balance_micros": balance.balance_micros.to_string(),
            "reserved_micros": balance.reserved_micros.to_string(), "available_micros": balance.available_micros().to_string(),
        })),
        "postpaid": postpaid,
    }))
}

fn balance_error(err: postpaid::PostpaidError) -> Response {
    match err {
        postpaid::PostpaidError::Database(err) => storage_error(err),
        other => {
            tracing::warn!(error = %other, "tenant billing balance unavailable");
            error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Billing balance unavailable.",
            )
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CdrQuery {
    from_ms: i64,
    until_ms: i64,
    limit: Option<u16>,
    before_ended_ms: Option<i64>,
    before_id: Option<Uuid>,
}

async fn cdrs(
    State(state): State<WsState>,
    Extension(claims): Extension<Claims>,
    Path(id): Path<String>,
    Query(input): Query<CdrQuery>,
) -> Response {
    let Some(tenancy) = state.tenancy else {
        return unavailable();
    };
    if !claims.allows("cdrs:read") {
        return denied();
    }
    let mut tx = match visible(&tenancy, &claims, &id).await {
        Ok(tx) => tx,
        Err(response) => return response,
    };
    let limit = input.limit.unwrap_or(100);
    let cursor_ok = match (input.before_ended_ms, input.before_id) {
        (None, None) => true,
        (Some(time), Some(id)) => (input.from_ms..input.until_ms).contains(&time) && !id.is_nil(),
        _ => false,
    };
    if input.from_ms < 0
        || input.until_ms <= input.from_ms
        || !(1..=100).contains(&limit)
        || !cursor_ok
    {
        return error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Invalid billing CDR range, limit, or cursor.",
        );
    }
    type Row = (
        String,
        String,
        String,
        String,
        i64,
        Option<i64>,
        i64,
        bool,
        Option<String>,
        Option<i64>,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<bool>,
    );
    let rows: Vec<Row> = match sqlx::query_as(
        "SELECT c.id, c.call_id, c.source, c.destination, c.started_ms, c.answered_ms, c.ended_ms, i.id IS NOT NULL,
                pa.currency, p.charged_micros, oa.currency, o.charged_micros, d.seconds, d.nanos, d.from_checkpoint
         FROM console_tenant_cdrs c
         LEFT JOIN console_tenant_interrupted_calls i ON i.tenant_id = c.tenant_id AND i.id = c.id
         LEFT JOIN console_prepaid_reservations p ON p.tenant_id = c.tenant_id AND p.reference = c.id
         LEFT JOIN console_prepaid_accounts pa ON pa.tenant_id = p.tenant_id
         LEFT JOIN console_postpaid_reservations o ON o.tenant_id = c.tenant_id AND o.reference = c.id
         LEFT JOIN console_postpaid_accounts oa ON oa.tenant_id = o.tenant_id
         LEFT JOIN console_wholesale_billed_duration d ON d.tenant_id = c.tenant_id AND d.reference = c.id
         WHERE c.tenant_id = ? AND c.ended_ms > 0 AND c.ended_ms >= ? AND c.ended_ms < ?
           AND (p.reference IS NOT NULL OR o.reference IS NOT NULL)
           AND (? IS NULL OR (c.ended_ms, c.id) < (?, ?))
         ORDER BY c.ended_ms DESC, c.id DESC LIMIT ?",
    )
    .bind(&id).bind(input.from_ms).bind(input.until_ms)
    .bind(input.before_ended_ms).bind(input.before_ended_ms).bind(input.before_id.map(|cursor| cursor.to_string()))
    .bind(i64::from(limit) + 1).fetch_all(&mut *tx).await {
        Ok(rows) => rows,
        Err(err) => return storage_error(err),
    };
    if let Err(err) = tx.commit().await {
        return storage_error(err);
    }
    let more = rows.len() > usize::from(limit);
    let mut next_cursor = None;
    let records: Vec<_> = rows.into_iter().take(usize::from(limit)).enumerate().map(|(index, row)| {
        let (id, call_id, source, destination, started_ms, answered_ms, ended_ms, interrupted,
            prepaid, prepaid_charge, postpaid, postpaid_charge, seconds, nanos, from_checkpoint) = row;
        if more && index + 1 == usize::from(limit) {
            next_cursor = Some(json!({"before_ended_ms": ended_ms, "before_id": id}));
        }
        let (mode, currency, charge) = match (prepaid, postpaid) {
            (Some(currency), None) => ("prepaid", Some(currency), prepaid_charge),
            (None, Some(currency)) => ("postpaid", Some(currency), postpaid_charge),
            _ => ("ambiguous", None, None),
        };
        let duration = match (seconds, nanos, from_checkpoint) {
            (Some(seconds), Some(nanos), Some(checkpoint)) => Some(json!({"seconds": seconds, "nanos": nanos, "from_checkpoint": checkpoint})),
            _ => None,
        };
        json!({
            "id": id, "call_id": call_id, "source": source, "destination": destination,
            "started_ms": started_ms, "answered_ms": answered_ms, "ended_ms": ended_ms, "interrupted": interrupted,
            "billing_mode": mode, "currency": currency, "retail_micros": charge.map(|value| value.to_string()),
            "duration": duration,
        })
    }).collect();
    confidential(json!({"cdrs": records, "next_cursor": next_cursor}))
}
