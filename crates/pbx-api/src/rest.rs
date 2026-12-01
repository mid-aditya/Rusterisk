//! REST API implementation using axum

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{Message, WebSocket};
use axum::{
    body::Body,
    extract::{Path, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    middleware,
    response::{IntoResponse, Json, Response},
    routing::{delete, get, post, put},
    Router,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::auth::AuthManager;
use crate::metrics::MetricsExporter;
use crate::webhook::WebhookManager;
use crate::ws::WsEvent;

/// REST API configuration
#[derive(Debug, Clone)]
pub struct RestConfig {
    pub bind_addr: SocketAddr,
    pub cors_enabled: bool,
    pub rate_limit_rps: u32,
    pub request_timeout: Duration,
    pub max_body_size: usize,
    pub tls_cert: Option<String>,
    pub tls_key: Option<String>,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8080".parse().unwrap(),
            cors_enabled: true,
            rate_limit_rps: 100,
            request_timeout: Duration::from_secs(30),
            max_body_size: 1024 * 1024, // 1MB
            tls_cert: None,
            tls_key: None,
        }
    }
}

/// REST API server
pub struct RestApi {
    config: RestConfig,
    router: Router,
    auth: Arc<AuthManager>,
    metrics: Arc<MetricsExporter>,
    webhook: Arc<WebhookManager>,
    event_tx: broadcast::Sender<WsEvent>,
    state: Arc<RestState>,
}

#[derive(Clone)]
struct RestState {
    auth: Arc<AuthManager>,
    metrics: Arc<MetricsExporter>,
    webhook: Arc<WebhookManager>,
    event_tx: broadcast::Sender<WsEvent>,
}

impl RestApi {
    pub async fn new(
        config: RestConfig,
        auth: Arc<AuthManager>,
        metrics: Arc<MetricsExporter>,
        webhook: Arc<WebhookManager>,
    ) -> Result<Self, crate::ApiError> {
        let (event_tx, _event_rx) = broadcast::channel(1000);
        let state = Arc::new(RestState {
            auth: auth.clone(),
            metrics: metrics.clone(),
            webhook: webhook.clone(),
            event_tx: event_tx.clone(),
        });

        let router = Self::create_router(state.clone());

        Ok(Self {
            config,
            router,
            auth,
            metrics,
            webhook,
            event_tx,
            state,
        })
    }

    fn create_router(state: Arc<RestState>) -> Router {
        let mut router = Router::new()
            // Health check
            .route("/health", get(health_check))
            .route("/ready", get(readiness_check))
            // Call control
            .route("/api/v1/calls", get(list_calls))
            .route("/api/v1/calls", post(originate_call))
            .route("/api/v1/calls/:call_id", get(get_call))
            .route("/api/v1/calls/:call_id", delete(hangup_call))
            .route("/api/v1/calls/:call_id/hold", post(hold_call))
            .route("/api/v1/calls/:call_id/unhold", post(unhold_call))
            .route("/api/v1/calls/:call_id/transfer", post(transfer_call))
            .route("/api/v1/calls/:call_id/record", post(start_recording))
            .route("/api/v1/calls/:call_id/record", delete(stop_recording))
            .route("/api/v1/calls/:call_id/dtmf", post(send_dtmf))
            // Queue management
            .route("/api/v1/queues", get(list_queues))
            .route("/api/v1/queues", post(create_queue))
            .route("/api/v1/queues/:queue_id", get(get_queue))
            .route("/api/v1/queues/:queue_id", put(update_queue))
            .route("/api/v1/queues/:queue_id", delete(delete_queue))
            .route("/api/v1/queues/:queue_id/stats", get(queue_stats))
            .route("/api/v1/queues/:queue_id/calls", get(queue_calls))
            .route("/api/v1/queues/:queue_id/agents", get(queue_agents))
            // Agent management
            .route("/api/v1/agents", get(list_agents))
            .route("/api/v1/agents", post(create_agent))
            .route("/api/v1/agents/:agent_id", get(get_agent))
            .route("/api/v1/agents/:agent_id", put(update_agent))
            .route("/api/v1/agents/:agent_id", delete(delete_agent))
            .route("/api/v1/agents/:agent_id/state", put(set_agent_state))
            .route("/api/v1/agents/:agent_id/stats", get(agent_stats))
            // CDR/CEL
            .route("/api/v1/cdrs", get(list_cdrs))
            .route("/api/v1/cdrs/:cdr_id", get(get_cdr))
            .route("/api/v1/cel", get(list_cel))
            // Configuration
            .route("/api/v1/config", get(get_config))
            .route("/api/v1/config", put(update_config))
            // Webhooks
            .route("/api/v1/webhooks", get(list_webhooks))
            .route("/api/v1/webhooks", post(create_webhook))
            .route("/api/v1/webhooks/:webhook_id", get(get_webhook))
            .route("/api/v1/webhooks/:webhook_id", put(update_webhook))
            .route("/api/v1/webhooks/:webhook_id", delete(delete_webhook))
            .route("/api/v1/webhooks/:webhook_id/test", post(test_webhook))
            // Metrics
            .route("/metrics", get(prometheus_metrics))
            // WebSocket for real-time events
            .route("/api/v1/events", get(websocket_events))
            .with_state(state);

        // Add authentication middleware
        // router = router.layer(middleware::from_fn_with_state(state.clone(), auth_middleware));

        // Add CORS if enabled
        // if config.cors_enabled { ... }

        router
    }

    pub async fn start(&self) -> Result<tokio::task::JoinHandle<()>, crate::ApiError> {
        let config = self.config.clone();
        let router = self.router.clone();

        let handle = tokio::spawn(async move {
            info!("Starting REST API on {}", config.bind_addr);

            let listener = match tokio::net::TcpListener::bind(config.bind_addr).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!("Failed to bind REST API: {}", e);
                    return;
                }
            };

            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(shutdown_signal())
                .await
            {
                tracing::error!("REST API server error: {}", e);
            }
        });

        Ok(handle)
    }

    pub async fn stop(&self) -> Result<(), crate::ApiError> {
        // Graceful shutdown handled by shutdown_signal
        Ok(())
    }

    pub fn broadcast_event(&self, event: WsEvent) {
        let _ = self.event_tx.send(event);
    }
}

// Health check endpoints
#[axum::debug_handler]
async fn health_check() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "healthy" }))
}

#[axum::debug_handler]
async fn readiness_check() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ready" }))
}

// Call control handlers
#[axum::debug_handler]
async fn list_calls(State(_state): State<Arc<RestState>>) -> impl IntoResponse {
    // Return list of active calls
    Json(serde_json::json!({ "calls": [] }))
}

#[axum::debug_handler]
async fn originate_call(
    State(state): State<Arc<RestState>>,
    Json(payload): Json<OriginateCallRequest>,
) -> impl IntoResponse {
    debug!("Originate call: {:?}", payload);
    // Implementation would use pbx-sip to originate
    Json(OriginateCallResponse {
        call_id: Uuid::new_v4(),
        status: "originating".to_string(),
    })
}

#[axum::debug_handler]
async fn get_call(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "call_id": call_id }))
}

#[axum::debug_handler]
async fn hangup_call(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Hangup call: {}", call_id);
    StatusCode::NO_CONTENT
}

#[axum::debug_handler]
async fn hold_call(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Hold call: {}", call_id);
    Json(serde_json::json!({ "call_id": call_id, "held": true }))
}

#[axum::debug_handler]
async fn unhold_call(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Unhold call: {}", call_id);
    Json(serde_json::json!({ "call_id": call_id, "held": false }))
}

#[axum::debug_handler]
async fn transfer_call(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
    Json(payload): Json<TransferCallRequest>,
) -> impl IntoResponse {
    debug!("Transfer call {} to {}", call_id, payload.target);
    Json(serde_json::json!({ "call_id": call_id, "transferred_to": payload.target }))
}

#[axum::debug_handler]
async fn start_recording(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
    Json(payload): Json<RecordingRequest>,
) -> impl IntoResponse {
    debug!("Start recording call: {}", call_id);
    Json(serde_json::json!({ "call_id": call_id, "recording_id": Uuid::new_v4() }))
}

#[axum::debug_handler]
async fn stop_recording(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Stop recording call: {}", call_id);
    Json(serde_json::json!({ "call_id": call_id, "stopped": true }))
}

#[axum::debug_handler]
async fn send_dtmf(
    State(_state): State<Arc<RestState>>,
    Path(call_id): Path<Uuid>,
    Json(payload): Json<DtmfRequest>,
) -> impl IntoResponse {
    debug!("Send DTMF {} to call {}", payload.digit, call_id);
    Json(serde_json::json!({ "call_id": call_id, "sent": payload.digit }))
}

// Queue handlers
#[axum::debug_handler]
async fn list_queues(State(_state): State<Arc<RestState>>) -> impl IntoResponse {
    Json(serde_json::json!({ "queues": [] }))
}

#[axum::debug_handler]
async fn create_queue(
    State(_state): State<Arc<RestState>>,
    Json(payload): Json<CreateQueueRequest>,
) -> impl IntoResponse {
    debug!("Create queue: {:?}", payload);
    Json(CreateQueueResponse {
        queue_id: Uuid::new_v4(),
    })
}

#[axum::debug_handler]
async fn get_queue(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "queue_id": queue_id }))
}

#[axum::debug_handler]
async fn update_queue(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
    Json(payload): Json<UpdateQueueRequest>,
) -> impl IntoResponse {
    debug!("Update queue: {}", queue_id);
    Json(serde_json::json!({ "queue_id": queue_id, "updated": true }))
}

#[axum::debug_handler]
async fn delete_queue(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Delete queue: {}", queue_id);
    StatusCode::NO_CONTENT
}

#[axum::debug_handler]
async fn queue_stats(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "queue_id": queue_id, "stats": {} }))
}

#[axum::debug_handler]
async fn queue_calls(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "queue_id": queue_id, "calls": [] }))
}

#[axum::debug_handler]
async fn queue_agents(
    State(_state): State<Arc<RestState>>,
    Path(queue_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "queue_id": queue_id, "agents": [] }))
}

// Agent handlers
#[axum::debug_handler]
async fn list_agents(State(_state): State<Arc<RestState>>) -> impl IntoResponse {
    Json(serde_json::json!({ "agents": [] }))
}

#[axum::debug_handler]
async fn create_agent(
    State(_state): State<Arc<RestState>>,
    Json(payload): Json<CreateAgentRequest>,
) -> impl IntoResponse {
    debug!("Create agent: {:?}", payload);
    Json(CreateAgentResponse {
        agent_id: Uuid::new_v4(),
    })
}

#[axum::debug_handler]
async fn get_agent(
    State(_state): State<Arc<RestState>>,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "agent_id": agent_id }))
}

#[axum::debug_handler]
async fn update_agent(
    State(_state): State<Arc<RestState>>,
    Path(agent_id): Path<Uuid>,
    Json(payload): Json<UpdateAgentRequest>,
) -> impl IntoResponse {
    debug!("Update agent: {}", agent_id);
    Json(serde_json::json!({ "agent_id": agent_id, "updated": true }))
}

#[axum::debug_handler]
async fn delete_agent(
    State(_state): State<Arc<RestState>>,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Delete agent: {}", agent_id);
    StatusCode::NO_CONTENT
}

#[axum::debug_handler]
async fn set_agent_state(
    State(_state): State<Arc<RestState>>,
    Path(agent_id): Path<Uuid>,
    Json(payload): Json<SetAgentStateRequest>,
) -> impl IntoResponse {
    debug!("Set agent {} state: {:?}", agent_id, payload.state);
    Json(serde_json::json!({ "agent_id": agent_id, "state": payload.state }))
}

#[axum::debug_handler]
async fn agent_stats(
    State(_state): State<Arc<RestState>>,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "agent_id": agent_id, "stats": {} }))
}

// CDR/CEL handlers
#[axum::debug_handler]
async fn list_cdrs(
    State(_state): State<Arc<RestState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "cdrs": [], "params": params }))
}

#[axum::debug_handler]
async fn get_cdr(
    State(_state): State<Arc<RestState>>,
    Path(cdr_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "cdr_id": cdr_id }))
}

#[axum::debug_handler]
async fn list_cel(
    State(_state): State<Arc<RestState>>,
    Query(params): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "cel": [], "params": params }))
}

// Config handlers
#[axum::debug_handler]
async fn get_config(State(_state): State<Arc<RestState>>) -> impl IntoResponse {
    Json(serde_json::json!({}))
}

#[axum::debug_handler]
async fn update_config(
    State(_state): State<Arc<RestState>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    debug!("Update config: {:?}", payload);
    Json(serde_json::json!({ "updated": true }))
}

// Webhook handlers
#[axum::debug_handler]
async fn list_webhooks(State(_state): State<Arc<RestState>>) -> impl IntoResponse {
    Json(serde_json::json!({ "webhooks": [] }))
}

#[axum::debug_handler]
async fn create_webhook(
    State(_state): State<Arc<RestState>>,
    Json(payload): Json<CreateWebhookRequest>,
) -> impl IntoResponse {
    debug!("Create webhook: {:?}", payload);
    Json(CreateWebhookResponse {
        webhook_id: Uuid::new_v4(),
    })
}

#[axum::debug_handler]
async fn get_webhook(
    State(_state): State<Arc<RestState>>,
    Path(webhook_id): Path<Uuid>,
) -> impl IntoResponse {
    Json(serde_json::json!({ "webhook_id": webhook_id }))
}

#[axum::debug_handler]
async fn update_webhook(
    State(_state): State<Arc<RestState>>,
    Path(webhook_id): Path<Uuid>,
    Json(payload): Json<UpdateWebhookRequest>,
) -> impl IntoResponse {
    debug!("Update webhook: {}", webhook_id);
    Json(serde_json::json!({ "webhook_id": webhook_id, "updated": true }))
}

#[axum::debug_handler]
async fn delete_webhook(
    State(_state): State<Arc<RestState>>,
    Path(webhook_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Delete webhook: {}", webhook_id);
    StatusCode::NO_CONTENT
}

#[axum::debug_handler]
async fn test_webhook(
    State(_state): State<Arc<RestState>>,
    Path(webhook_id): Path<Uuid>,
) -> impl IntoResponse {
    debug!("Test webhook: {}", webhook_id);
    Json(serde_json::json!({ "webhook_id": webhook_id, "test_sent": true }))
}

// Metrics
#[axum::debug_handler]
async fn prometheus_metrics(State(state): State<Arc<RestState>>) -> impl IntoResponse {
    let metrics = state.metrics.gather();
    Response::builder()
        .header("Content-Type", "text/plain; version=0.0.4")
        .body(Body::from(metrics))
        .unwrap()
}

// WebSocket for real-time events
async fn websocket_events(ws: WebSocketUpgrade, State(state): State<Arc<RestState>>) -> Response {
    ws.on_upgrade(|socket| handle_ws_events(socket, state))
}

async fn handle_ws_events(mut socket: WebSocket, state: Arc<RestState>) {
    let mut event_rx = state.event_tx.subscribe();

    while let Ok(event) = event_rx.recv().await {
        let msg = match serde_json::to_string(&event) {
            Ok(s) => Message::Text(s.into()),
            Err(_) => continue,
        };

        if socket.send(msg).await.is_err() {
            break;
        }
    }
}

// Shutdown signal
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Shutdown signal received");
}

// Request/Response types

#[derive(Debug, Deserialize)]
pub struct OriginateCallRequest {
    pub from: String,
    pub to: String,
    pub from_name: Option<String>,
    pub timeout_secs: Option<u32>,
    pub variables: Option<HashMap<String, String>>,
}

#[derive(Debug, Serialize)]
pub struct OriginateCallResponse {
    pub call_id: Uuid,
    pub status: String,
}

#[derive(Debug, Deserialize)]
pub struct TransferCallRequest {
    pub target: String,
    pub transfer_type: Option<String>, // blind, attended
}

#[derive(Debug, Deserialize)]
pub struct RecordingRequest {
    pub format: Option<String>,    // wav, mp3
    pub direction: Option<String>, // in, out, both
}

#[derive(Debug, Deserialize)]
pub struct DtmfRequest {
    pub digit: String,
    pub duration_ms: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct CreateQueueRequest {
    pub name: String,
    pub strategy: Option<String>,
    pub max_size: Option<usize>,
    pub timeout_secs: Option<u64>,
    pub music_on_hold: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateQueueResponse {
    pub queue_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct UpdateQueueRequest {
    pub name: Option<String>,
    pub strategy: Option<String>,
    pub max_size: Option<usize>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateAgentRequest {
    pub name: String,
    pub extension: String,
    pub skills: Option<Vec<String>>,
    pub queues: Option<Vec<Uuid>>,
    pub max_concurrent_calls: Option<usize>,
}

#[derive(Debug, Serialize)]
pub struct CreateAgentResponse {
    pub agent_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct UpdateAgentRequest {
    pub name: Option<String>,
    pub extension: Option<String>,
    pub skills: Option<Vec<String>>,
    pub queues: Option<Vec<Uuid>>,
    pub max_concurrent_calls: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct SetAgentStateRequest {
    pub state: String, // available, pause, wrapup, logout
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateWebhookRequest {
    pub url: String,
    pub events: Vec<String>,
    pub secret: Option<String>,
    pub retry_policy: Option<RetryPolicy>,
}

#[derive(Debug, Serialize)]
pub struct CreateWebhookResponse {
    pub webhook_id: Uuid,
}

#[derive(Debug, Deserialize)]
pub struct UpdateWebhookRequest {
    pub url: Option<String>,
    pub events: Option<Vec<String>>,
    pub secret: Option<String>,
    pub enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct RetryPolicy {
    pub max_retries: u32,
    pub initial_delay_ms: u64,
    pub max_delay_ms: u64,
    pub backoff_multiplier: f32,
}
