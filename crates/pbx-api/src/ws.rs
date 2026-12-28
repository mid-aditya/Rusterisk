//! WebSocket server for real-time events and call control commands.
//!
//! The same listener also serves the embedded web console, JWT login/RBAC
//! endpoints and WebRTC offer/answer signaling.

use std::sync::Arc;

use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tracing::{debug, error, info};

use pbx_acd::Store;
use pbx_license::LicenseManager;
use pbx_media::webrtc::WebRtcSfu;
use pbx_sip::{ivr::IvrStore, DrainController};
use pbx_voicemail::VoicemailStore;

use crate::audit::AuditLog;
use crate::auth::AuthManager;
use crate::control::{CallController, ControlResponse};
use crate::metrics::MetricsExporter;
use crate::oidc::Oidc;
use crate::provisioning::Provisioning;
use crate::saml::Saml;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WsConfig {
    pub bind_addr: String,
    pub max_connections: usize,
    pub ping_interval_secs: u64,
}

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:8081".to_string(),
            max_connections: 1000,
            ping_interval_secs: 30,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type")]
pub enum WsEvent {
    CallStateChanged {
        call_id: String,
        state: String,
    },
    AgentStateChanged {
        agent_id: String,
        state: String,
    },
    QueueStatsUpdated {
        queue_id: String,
        waiting: usize,
    },
    CdrGenerated {
        call_id: String,
    },
    Transcript {
        call_id: String,
        session_id: String,
        text: String,
        is_final: bool,
        confidence: f32,
    },
    Custom {
        event: String,
        data: serde_json::Value,
    },
}

#[derive(Clone)]
pub(crate) struct WsState {
    pub(crate) controller: Option<Arc<CallController>>,
    pub(crate) auth: Option<Arc<AuthManager>>,
    pub(crate) audit: Option<Arc<AuditLog>>,
    pub(crate) oidc: Option<Arc<Oidc>>,
    pub(crate) saml: Option<Arc<Saml>>,
    pub(crate) provisioning: Option<Arc<Provisioning>>,
    pub(crate) webrtc: Option<Arc<WebRtcSfu>>,
    pub(crate) metrics: Option<Arc<MetricsExporter>>,
    pub(crate) store: Option<Arc<Store>>,
    pub(crate) drain: Option<DrainController>,
    pub(crate) license: Option<Arc<LicenseManager>>,
    pub(crate) ivr: Option<Arc<IvrStore>>,
    pub(crate) voicemail: Option<Arc<VoicemailStore>>,
    pub(crate) tenancy: Option<Arc<crate::Tenancy>>,
    pub(crate) event_tx: broadcast::Sender<WsEvent>,
}

pub struct WsServer {
    config: WsConfig,
    state: WsState,
}

impl WsServer {
    pub fn new(config: WsConfig) -> Self {
        let (event_tx, _) = broadcast::channel(1000);
        Self {
            config,
            state: WsState {
                controller: None,
                auth: None,
                audit: None,
                oidc: None,
                saml: None,
                provisioning: None,
                webrtc: None,
                metrics: None,
                store: None,
                drain: None,
                license: None,
                ivr: None,
                voicemail: None,
                tenancy: None,
                event_tx,
            },
        }
    }

    pub fn with_controller(config: WsConfig, controller: Arc<CallController>) -> Self {
        let mut server = Self::new(config);
        server.state.controller = Some(controller);
        server
    }

    pub fn with_auth(mut self, auth: Arc<AuthManager>) -> Self {
        self.state.auth = Some(auth);
        self
    }

    pub fn with_audit_log(mut self, audit: Arc<AuditLog>) -> Self {
        self.state.audit = Some(audit);
        self
    }

    pub fn with_oidc(mut self, oidc: Arc<Oidc>) -> Self {
        self.state.oidc = Some(oidc);
        self
    }

    pub fn with_saml(mut self, saml: Arc<Saml>) -> Self {
        self.state.saml = Some(saml);
        self
    }

    pub fn with_provisioning(mut self, provisioning: Arc<Provisioning>) -> Self {
        self.state.provisioning = Some(provisioning);
        self
    }

    pub fn with_webrtc(mut self, webrtc: Arc<WebRtcSfu>) -> Self {
        self.state.webrtc = Some(webrtc);
        self
    }

    pub fn with_metrics(mut self, metrics: Arc<MetricsExporter>) -> Self {
        self.state.metrics = Some(metrics);
        self
    }

    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.state.store = Some(store);
        self
    }

    pub fn with_drain(mut self, drain: DrainController) -> Self {
        self.state.drain = Some(drain);
        self
    }

    pub fn with_license(mut self, license: Arc<LicenseManager>) -> Self {
        self.state.license = Some(license);
        self
    }

    pub fn with_ivr(mut self, ivr: Arc<IvrStore>) -> Self {
        self.state.ivr = Some(ivr);
        self
    }

    pub fn with_voicemail(mut self, voicemail: Arc<VoicemailStore>) -> Self {
        self.state.voicemail = Some(voicemail);
        self
    }

    pub fn with_tenancy(mut self, tenancy: Arc<crate::Tenancy>) -> Self {
        self.state.tenancy = Some(tenancy);
        self
    }

    pub fn event_sender(&self) -> broadcast::Sender<WsEvent> {
        self.state.event_tx.clone()
    }

    /// Start listening on the configured address in a background task.
    pub fn start(&self) -> tokio::task::JoinHandle<()> {
        let config = self.config.clone();
        let state = self.state.clone();
        info!("Starting WebSocket/console server on {}", config.bind_addr);
        tokio::spawn(async move {
            match TcpListener::bind(&config.bind_addr).await {
                Ok(listener) => listen(listener, state).await,
                Err(error) => error!(%error, addr = %config.bind_addr, "WebSocket bind failed"),
            }
        })
    }

    /// Serve on a pre-bound listener (useful for ephemeral ports and tests).
    pub fn serve_listener(&self, listener: TcpListener) -> tokio::task::JoinHandle<()> {
        let state = self.state.clone();
        let addr = listener
            .local_addr()
            .map(|addr| addr.to_string())
            .unwrap_or_default();
        info!("Starting WebSocket/console server on {}", addr);
        tokio::spawn(async move { listen(listener, state).await })
    }

    pub async fn stop(&self) -> Result<(), String> {
        info!("Stopping WebSocket server");
        Ok(())
    }

    pub fn broadcast_event(&self, event: WsEvent) {
        let _ = self.state.event_tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<WsEvent> {
        self.state.event_tx.subscribe()
    }

    pub fn controller(&self) -> Option<&Arc<CallController>> {
        self.state.controller.as_ref()
    }
}

async fn listen(listener: TcpListener, state: WsState) {
    let app = crate::console::app(state);
    if let Err(error) = axum::serve(listener, app).await {
        error!(%error, "WebSocket/console server stopped");
    }
}

pub(crate) async fn ws_handler(State(state): State<WsState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: WsState) {
    use axum::extract::ws::Message;
    use futures_util::{SinkExt, StreamExt};

    let (mut sender, mut receiver) = socket.split();
    let mut events = state.event_tx.subscribe();
    loop {
        tokio::select! {
            incoming = receiver.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    let response = match &state.controller {
                        Some(controller) => controller.handle_json(&text).await,
                        None => ControlResponse::error(None, "control backend not configured"),
                    };
                    let payload = serde_json::to_string(&response)
                        .unwrap_or_else(|_| r#"{"ok":false,"error":"serialize failed"}"#.to_string());
                    if sender.send(Message::Text(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Binary(data))) => {
                    debug!(bytes = data.len(), "ignoring binary WebSocket message");
                }
                Some(Ok(Message::Ping(payload))) => {
                    if sender.send(Message::Pong(payload)).await.is_err() {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            },
            event = events.recv() => {
                if let Ok(event) = event {
                    if let Ok(payload) = serde_json::to_string(&event) {
                        if sender.send(Message::Text(payload)).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}
