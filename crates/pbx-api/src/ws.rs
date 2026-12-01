//! WebSocket server for real-time events

use crate::auth::AuthManager;
use crate::metrics::MetricsExporter;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    Custom {
        event: String,
        data: serde_json::Value,
    },
}

pub struct WsServer {
    config: WsConfig,
    auth: Arc<AuthManager>,
    metrics: Arc<MetricsExporter>,
    event_tx: broadcast::Sender<WsEvent>,
}

impl WsServer {
    pub fn new(config: WsConfig, auth: Arc<AuthManager>, metrics: Arc<MetricsExporter>) -> Self {
        let (event_tx, _) = broadcast::channel(1000);
        Self {
            config,
            auth,
            metrics,
            event_tx,
        }
    }

    pub fn start(&self) -> tokio::task::JoinHandle<()> {
        let config = self.config.clone();
        let event_rx = self.subscribe();
        info!("Starting WebSocket server on {}", config.bind_addr);
        // TODO: Implement actual WebSocket server with axum/tungstenite
        tokio::spawn(async move {
            let mut rx = event_rx;
            while let Ok(event) = rx.recv().await {
                tracing::debug!(?event, "WebSocket event received");
            }
        })
    }

    pub async fn stop(&self) -> Result<(), String> {
        info!("Stopping WebSocket server");
        Ok(())
    }

    pub fn broadcast_event(&self, event: WsEvent) {
        let _ = self.event_tx.send(event);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<WsEvent> {
        self.event_tx.subscribe()
    }
}
