//! Embedded web console, JWT login, RBAC middleware and WebRTC signaling.

use axum::extract::{MatchedPath, Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{Html, IntoResponse, Json, Response};
use axum::routing::{delete, get, post};
use axum::{Extension, Router};
use pbx_acd::{call_uuid, TranscriptRecord};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::audit::AuditAction;
use crate::auth::{Claims, Role};
use crate::provisioning::{INVENTORY_PATH, PROFILE_PREFIX};
use crate::ws::WsState;

const CONSOLE_HTML: &str = include_str!("../assets/console.html");

pub(crate) fn app(state: WsState) -> Router {
    Router::new()
        .route("/", get(index_html))
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route("/api/v1/auth/login", post(login))
        .merge(crate::oidc::routes())
        .merge(crate::saml::routes())
        .route("/api/v1/auth/me", get(me))
        .merge(crate::tenants::routes())
        .route("/api/v1/webrtc/offer", post(webrtc_offer))
        .route("/api/v1/webrtc/:peer_id", delete(webrtc_close))
        .route("/api/v1/calls", get(list_calls).post(create_call))
        .route("/api/v1/queues", get(list_queues))
        .route("/api/v1/agents", get(list_agents))
        .route("/api/v1/cdrs", get(list_cdrs))
        .route("/api/v1/cel", get(list_cel))
        .route("/api/v1/transcripts", get(list_transcripts))
        .route("/api/v1/admin/drain", post(drain_now))
        .route("/api/v1/license", get(get_license))
        .merge(crate::ivr::routes())
        .merge(crate::voicemail::routes())
        .merge(crate::provisioning::routes())
        .route("/api/v1/config", get(get_config).put(update_config))
        .route("/api/v1/webhooks", get(list_webhooks).post(create_webhook))
        .route("/metrics", get(metrics_text))
        .route("/ws", get(crate::ws::ws_handler))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state)
}

async fn index_html() -> Html<&'static str> {
    Html(CONSOLE_HTML)
}

async fn health() -> impl IntoResponse {
    Json(json!({ "status": "healthy" }))
}

async fn ready(State(state): State<WsState>) -> Response {
    let draining = state
        .drain
        .as_ref()
        .is_some_and(|drain| drain.is_draining());
    if draining {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "draining" })),
        )
            .into_response();
    }
    Json(json!({ "status": "ready" })).into_response()
}

async fn get_license(State(state): State<WsState>) -> Response {
    let Some(license) = state.license.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "license management is not configured" })),
        )
            .into_response();
    };
    let evaluation = license.evaluation(std::time::SystemTime::now());
    match serde_json::to_value(&evaluation) {
        Ok(value) => Json(value).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response(),
    }
}

async fn drain_now(State(state): State<WsState>) -> Response {
    let Some(drain) = state.drain.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "drain control is not configured" })),
        )
            .into_response();
    };
    let newly_triggered = drain.trigger();
    Json(json!({
        "draining": true,
        "newly_triggered": newly_triggered,
    }))
    .into_response()
}

fn is_public(path: &str) -> bool {
    crate::oidc::public_route(path).is_some()
        || crate::saml::public_route(path).is_some()
        || path.starts_with(PROFILE_PREFIX)
        || matches!(
            path,
            "/" | "/health" | "/ready" | "/favicon.ico" | "/api/v1/auth/login"
        )
}

fn auth_header(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let token = raw
        .strip_prefix("Bearer ")
        .or_else(|| raw.strip_prefix("bearer "))
        .unwrap_or(raw)
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn api_key_header(headers: &HeaderMap) -> Option<String> {
    let token = headers.get("x-api-key")?.to_str().ok()?.trim();
    (!token.is_empty()).then(|| token.to_string())
}

fn query_token(query: Option<&str>) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter_map(|pair| pair.strip_prefix("token="))
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

fn required_permission(method: &Method, path: &str) -> Option<&'static str> {
    let write = !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS);
    if path == "/ws" {
        return Some("calls:write");
    }
    if path.starts_with("/api/v1/webrtc") {
        return Some("phone:use");
    }
    if path == "/api/v1/auth/me" {
        return None;
    }
    if path == "/api/v1/admin/drain" {
        return Some("config:write");
    }
    if path == "/api/v1/license" || path == INVENTORY_PATH {
        return Some("config:read");
    }
    if let Some(permission) = crate::ivr::permission(write, path) {
        return Some(permission);
    }
    if let Some(permission) = crate::voicemail::permission(write, path) {
        return Some(permission);
    }
    if path.starts_with("/api/v1/calls") {
        return Some(if write { "calls:write" } else { "calls:read" });
    }
    if path.starts_with("/api/v1/queues") {
        return Some(if write { "queues:write" } else { "queues:read" });
    }
    if path.starts_with("/api/v1/agents") {
        return Some(if write { "agents:write" } else { "agents:read" });
    }
    if path.starts_with("/api/v1/cdrs") || path.starts_with("/api/v1/cel") {
        return Some("cdrs:read");
    }
    if path.starts_with("/api/v1/transcripts") {
        return Some(if write {
            "transcripts:write"
        } else {
            "transcripts:read"
        });
    }
    if path.starts_with("/api/v1/webhooks") {
        return Some(if write {
            "webhooks:write"
        } else {
            "webhooks:read"
        });
    }
    if path.starts_with("/api/v1/config") {
        return Some(if write { "config:write" } else { "config:read" });
    }
    if path == "/metrics" {
        return Some("metrics:read");
    }
    None
}

fn anonymous_claims() -> Claims {
    Claims {
        sub: "anonymous".to_string(),
        name: "anonymous".to_string(),
        permissions: vec!["*".to_string()],
        role: Some(Role::Admin),
        exp: 0,
        iat: 0,
    }
}

fn claims_json(claims: &Claims) -> Value {
    let role = claims
        .role
        .map(Role::as_token)
        .unwrap_or(if claims.sub == "anonymous" {
            "anonymous"
        } else {
            "api_key"
        });
    json!({
        "username": claims.sub,
        "name": claims.name,
        "role": role,
        "permissions": claims.permissions,
    })
}

fn metric_path(path: &str) -> &'static str {
    if let Some(path) = crate::tenants::metric_path(path) {
        return path;
    }
    if path.starts_with(PROFILE_PREFIX) {
        return "/provision/:filename";
    }
    if path == INVENTORY_PATH {
        return INVENTORY_PATH;
    }
    if let Some(path) = crate::oidc::public_route(path).or_else(|| crate::saml::public_route(path))
    {
        return path;
    }
    match path {
        "/" => "/",
        "/health" => "/health",
        "/ready" => "/ready",
        "/metrics" => "/metrics",
        "/ws" => "/ws",
        "/api/v1/auth/login" => "/api/v1/auth/login",
        "/api/v1/auth/me" => "/api/v1/auth/me",
        "/api/v1/admin/drain" => "/api/v1/admin/drain",
        "/api/v1/license" => "/api/v1/license",
        "/api/v1/ivr" => "/api/v1/ivr",
        "/api/v1/ivr/simulate" => "/api/v1/ivr/simulate",
        "/api/v1/ivr/rollback" => "/api/v1/ivr/rollback",
        "/api/v1/voicemail" => "/api/v1/voicemail",
        "/api/v1/webrtc/offer" => "/api/v1/webrtc/offer",
        _ if path.starts_with("/api/v1/webrtc/") => "/api/v1/webrtc/:peer_id",
        _ if path.starts_with("/api/v1/voicemail") => "/api/v1/voicemail",
        _ if path.starts_with("/api/v1/calls") => "/api/v1/calls",
        _ if path.starts_with("/api/v1/queues") => "/api/v1/queues",
        _ if path.starts_with("/api/v1/agents") => "/api/v1/agents",
        _ if path.starts_with("/api/v1/cdrs") => "/api/v1/cdrs",
        _ if path.starts_with("/api/v1/cel") => "/api/v1/cel",
        _ if path.starts_with("/api/v1/transcripts") => "/api/v1/transcripts",
        _ if path.starts_with("/api/v1/config") => "/api/v1/config",
        _ if path.starts_with("/api/v1/webhooks") => "/api/v1/webhooks",
        _ => "other",
    }
}

async fn auth_middleware(State(state): State<WsState>, request: Request, next: Next) -> Response {
    let method = request.method().as_str().to_string();
    let path = metric_path(request.uri().path());
    let response = authorize_request(State(state), request, next).await;
    let status = response.status().as_u16().to_string();
    metrics::counter!(
        "rusterisk_http_requests_total",
        "method" => method.clone(),
        "path" => path,
        "status" => status.clone()
    )
    .increment(1);
    crate::telemetry::record_span(
        "http.request",
        &[
            ("method", method),
            ("path", path.to_string()),
            ("status", status),
        ],
    );
    response
}

async fn authorize_request(
    State(state): State<WsState>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let method = request.method().clone();
    if is_public(&path) {
        return next.run(request).await;
    }

    let route = metric_path(&path);
    let claims = match state.auth.as_ref() {
        Some(auth) => {
            let bearer = auth_header(request.headers());
            let api_key = api_key_header(request.headers());
            let query = if state.tenancy.is_none() || path == "/ws" {
                query_token(request.uri().query())
            } else {
                None
            };
            match auth
                .authenticate(bearer.as_deref(), api_key.as_deref(), query.as_deref())
                .await
            {
                Some(claims) => claims,
                None => {
                    if let Some(audit) = state.audit.as_ref().filter(|_| route != "other") {
                        audit
                            .record(
                                AuditAction::AccessDenied,
                                None,
                                &method,
                                route,
                                StatusCode::UNAUTHORIZED,
                            )
                            .await;
                    }
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "error": "unauthorized" })),
                    )
                        .into_response();
                }
            }
        }
        None if state.tenancy.is_some() => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "unauthorized" })),
            )
                .into_response();
        }
        None if path == INVENTORY_PATH => {
            return (StatusCode::UNAUTHORIZED, Json(json!({ "error": "Console authentication is required for the provisioning inventory." }))).into_response();
        }
        None if crate::ivr::permission(false, &path).is_some() => {
            if let Some(audit) = &state.audit {
                audit
                    .record(
                        AuditAction::AccessDenied,
                        None,
                        &method,
                        route,
                        StatusCode::UNAUTHORIZED,
                    )
                    .await;
            }
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "Console authentication is required for the IVR editor." })),
            )
                .into_response();
        }
        None => anonymous_claims(),
    };

    if let Some(tenancy) = &state.tenancy {
        let tenant_route = request
            .extensions()
            .get::<MatchedPath>()
            .is_some_and(|matched| crate::tenants::is_tenant_route(matched.as_str()));
        if claims.role.is_none()
            || (!tenancy.is_platform(&claims) && !tenant_route && path != "/api/v1/auth/me")
        {
            if let Some(audit) = &state.audit {
                audit
                    .record(
                        AuditAction::AccessDenied,
                        Some(&claims.sub),
                        &method,
                        route,
                        StatusCode::FORBIDDEN,
                    )
                    .await;
            }
            return (StatusCode::FORBIDDEN, Json(json!({ "error": "forbidden" }))).into_response();
        }
    }

    if let Some(permission) = required_permission(&method, &path) {
        if !claims.allows(permission) {
            if let Some(audit) = &state.audit {
                audit
                    .record(
                        AuditAction::AccessDenied,
                        Some(&claims.sub),
                        &method,
                        route,
                        StatusCode::FORBIDDEN,
                    )
                    .await;
            }
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "forbidden", "permission": permission })),
            )
                .into_response();
        }
    }
    let audit_write = state.audit.as_ref().filter(|_| {
        route.starts_with("/api/v1/")
            && matches!(
                method,
                Method::POST | Method::PUT | Method::PATCH | Method::DELETE
            )
    });
    let actor = if audit_write.is_some() && state.auth.is_some() {
        Some(claims.sub.clone())
    } else {
        None
    };
    request.extensions_mut().insert(claims);
    let response = next.run(request).await;
    if let Some(audit) = audit_write {
        audit
            .record(
                AuditAction::RestWrite,
                actor.as_deref(),
                &method,
                route,
                response.status(),
            )
            .await;
    }
    response
}

#[derive(Deserialize)]
struct LoginRequest {
    username: String,
    password: String,
    code: Option<String>,
}

async fn login(State(state): State<WsState>, Json(payload): Json<LoginRequest>) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "authentication is not configured" })),
        )
            .into_response();
    };
    let result = auth
        .login_with_code(
            &payload.username,
            &payload.password,
            payload.code.as_deref(),
        )
        .await;
    if let Some(audit) = &state.audit {
        let (actor, status) = match &result {
            Ok((_, claims)) => (Some(claims.sub.as_str()), StatusCode::OK),
            Err(_) => (None, StatusCode::UNAUTHORIZED),
        };
        audit
            .record(
                AuditAction::Login,
                actor,
                &Method::POST,
                "/api/v1/auth/login",
                status,
            )
            .await;
    }
    match result {
        Ok((token, claims)) => Json(json!({
            "token": token,
            "token_type": "Bearer",
            "expires_in": auth.config().jwt_expiry_secs,
            "user": claims_json(&claims),
        }))
        .into_response(),
        Err(_) => (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Invalid username, password, or authentication code." })),
        )
            .into_response(),
    }
}

async fn me(State(state): State<WsState>, Extension(claims): Extension<Claims>) -> Response {
    let mut body = claims_json(&claims);
    body["authenticated"] = json!(state.auth.is_some());
    Json(body).into_response()
}

#[derive(Debug, Deserialize)]
struct OfferRequest {
    sdp: String,
}

async fn webrtc_offer(State(state): State<WsState>, Json(request): Json<OfferRequest>) -> Response {
    let Some(sfu) = state.webrtc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "WebRTC SFU is not enabled" })),
        )
            .into_response();
    };
    if request.sdp.trim().is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "missing SDP offer" })),
        )
            .into_response();
    }
    let peer_id = Uuid::new_v4().to_string();
    match sfu.accept_audio_offer(&peer_id, &request.sdp) {
        Ok(answer) => {
            metrics::counter!("rusterisk_webrtc_offers_total").increment(1);
            crate::telemetry::record_span(
                "webrtc.offer",
                &[
                    ("peer_id", peer_id.clone()),
                    ("result", "answer".to_string()),
                ],
            );
            Json(json!({
                "type": "answer",
                "peer_id": peer_id,
                "sdp": answer,
            }))
            .into_response()
        }
        Err(error) => {
            metrics::counter!("rusterisk_webrtc_offer_errors_total").increment(1);
            (StatusCode::BAD_REQUEST, Json(json!({ "error": error }))).into_response()
        }
    }
}

async fn webrtc_close(State(state): State<WsState>, Path(peer_id): Path<String>) -> Response {
    let Some(sfu) = state.webrtc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "WebRTC SFU is not enabled" })),
        )
            .into_response();
    };
    sfu.remove_peer(&peer_id);
    metrics::counter!("rusterisk_webrtc_closes_total").increment(1);
    Json(json!({ "closed": true, "peer_id": peer_id })).into_response()
}

async fn list_calls() -> impl IntoResponse {
    Json(json!({ "calls": [] }))
}

async fn create_call(State(state): State<WsState>, Json(mut payload): Json<Value>) -> Response {
    let Some(controller) = state.controller.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "ok": false, "error": "call control backend not configured" })),
        )
            .into_response();
    };
    if let Some(object) = payload.as_object_mut() {
        let has_command = object.contains_key("command")
            || object.contains_key("action")
            || object.contains_key("type");
        if !has_command {
            object.insert(
                "command".to_string(),
                Value::String("originate".to_string()),
            );
        }
    }
    let response = controller.handle_json(&payload.to_string()).await;
    if response.ok {
        Json(response).into_response()
    } else {
        (StatusCode::BAD_REQUEST, Json(response)).into_response()
    }
}

async fn list_queues() -> impl IntoResponse {
    Json(json!({ "queues": [] }))
}

async fn list_agents() -> impl IntoResponse {
    Json(json!({ "agents": [] }))
}

async fn list_cdrs() -> impl IntoResponse {
    Json(json!({ "cdrs": [] }))
}

async fn list_cel() -> impl IntoResponse {
    Json(json!({ "cel": [] }))
}

#[derive(Debug, Deserialize, Default)]
struct TranscriptQuery {
    call_id: Option<String>,
    #[serde(default)]
    final_only: Option<bool>,
    limit: Option<usize>,
}

fn transcript_json(row: &TranscriptRecord) -> Value {
    let created_at = row
        .created_at
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    json!({
        "id": row.id.to_string(),
        "call_id": row.call_id.to_string(),
        "session_id": row.session_id,
        "source": row.source,
        "source_path": row.source_path,
        "text": row.text,
        "is_final": row.is_final,
        "confidence": row.confidence,
        "created_at": created_at,
    })
}

async fn list_transcripts(
    State(state): State<WsState>,
    Query(query): Query<TranscriptQuery>,
) -> Response {
    let Some(store) = state.store.as_ref() else {
        return Json(json!({ "transcripts": [], "storage_enabled": false })).into_response();
    };
    let result = if let Some(call_ref) = query.call_id.as_deref() {
        let call_id = Uuid::parse_str(call_ref).unwrap_or_else(|_| call_uuid(call_ref));
        store.transcripts_for_call(&call_id).await
    } else {
        store.recent_transcripts(query.limit.unwrap_or(100)).await
    };
    match result {
        Ok(rows) => {
            let final_only = query.final_only.unwrap_or(false);
            let transcripts: Vec<Value> = rows
                .into_iter()
                .filter(|row| !final_only || row.is_final)
                .map(|row| transcript_json(&row))
                .collect();
            Json(json!({ "transcripts": transcripts, "storage_enabled": true })).into_response()
        }
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": error.to_string() })),
        )
            .into_response(),
    }
}

async fn get_config() -> impl IntoResponse {
    Json(json!({ "config": {} }))
}

async fn update_config(Json(_payload): Json<Value>) -> impl IntoResponse {
    Json(json!({ "updated": true }))
}

async fn list_webhooks() -> impl IntoResponse {
    Json(json!({ "webhooks": [] }))
}

async fn create_webhook(Json(_payload): Json<Value>) -> impl IntoResponse {
    Json(json!({ "webhook_id": Uuid::new_v4(), "created": true }))
}

async fn metrics_text(State(state): State<WsState>) -> Response {
    let body = match state.metrics.as_ref() {
        Some(exporter) => exporter.render(),
        None => "# metrics exporter not enabled\n".to_string(),
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_map_follows_methods_and_resources() {
        assert_eq!(
            required_permission(&Method::GET, "/api/v1/calls"),
            Some("calls:read")
        );
        assert_eq!(
            required_permission(&Method::POST, "/api/v1/calls"),
            Some("calls:write")
        );
        assert_eq!(
            required_permission(&Method::DELETE, "/api/v1/queues/1"),
            Some("queues:write")
        );
        assert_eq!(
            required_permission(&Method::GET, "/api/v1/cel"),
            Some("cdrs:read")
        );
        assert_eq!(
            required_permission(&Method::GET, "/api/v1/transcripts"),
            Some("transcripts:read")
        );
        assert_eq!(
            required_permission(&Method::POST, "/api/v1/webrtc/offer"),
            Some("phone:use")
        );
        assert_eq!(
            required_permission(&Method::GET, "/ws"),
            Some("calls:write")
        );
        assert_eq!(required_permission(&Method::GET, "/api/v1/auth/me"), None);
        assert_eq!(
            required_permission(&Method::PUT, "/api/v1/config"),
            Some("config:write")
        );
        assert_eq!(
            required_permission(&Method::GET, "/metrics"),
            Some("metrics:read")
        );
    }

    #[test]
    fn metric_paths_are_normalised_to_low_cardinality_labels() {
        assert_eq!(metric_path("/api/v1/calls"), "/api/v1/calls");
        assert_eq!(metric_path("/api/v1/webrtc/offer"), "/api/v1/webrtc/offer");
        assert_eq!(
            metric_path("/api/v1/webrtc/abc-123"),
            "/api/v1/webrtc/:peer_id"
        );
        assert_eq!(metric_path("/api/v1/queues/42/stats"), "/api/v1/queues");
        assert_eq!(metric_path("/unknown/path"), "other");
    }

    #[test]
    fn public_paths_and_token_extraction() {
        for path in ["/", "/health", "/ready", "/api/v1/auth/login"] {
            assert!(is_public(path), "{path} should be public");
        }
        assert!(!is_public("/api/v1/calls"));
        assert_eq!(
            query_token(Some("foo=1&token=abc.def&bar=2")),
            Some("abc.def".to_string())
        );
        assert_eq!(query_token(Some("foo=1")), None);
        assert_eq!(query_token(None), None);
    }
}
