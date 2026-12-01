//! Webhook system for external integrations

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub endpoints: Vec<WebhookEndpoint>,
    pub retry_attempts: u32,
    pub timeout_secs: u64,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            endpoints: Vec::new(),
            retry_attempts: 3,
            timeout_secs: 10,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookEndpoint {
    pub id: String,
    pub url: String,
    pub events: Vec<String>,
    pub secret: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum WebhookEvent {
    CallStarted {
        call_id: String,
        from: String,
        to: String,
    },
    CallAnswered {
        call_id: String,
        agent_id: String,
    },
    CallEnded {
        call_id: String,
        duration_secs: u64,
        reason: String,
    },
    CallRecordingReady {
        call_id: String,
        url: String,
    },
    AgentStateChanged {
        agent_id: String,
        state: String,
    },
    QueueStatsUpdated {
        queue_id: String,
        waiting: usize,
        agents_available: usize,
    },
    CdrGenerated {
        call_id: String,
        cdr: serde_json::Value,
    },
    Custom {
        event: String,
        data: serde_json::Value,
    },
}

pub struct WebhookManager {
    config: WebhookConfig,
    client: reqwest::Client,
    endpoints: Arc<RwLock<HashMap<String, WebhookEndpoint>>>,
}

impl WebhookManager {
    pub fn new(config: WebhookConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(config.timeout_secs))
            .build()
            .unwrap();

        let endpoints = config
            .endpoints
            .iter()
            .cloned()
            .map(|e| (e.id.clone(), e))
            .collect();

        Self {
            config,
            client,
            endpoints: Arc::new(RwLock::new(endpoints)),
        }
    }

    pub async fn trigger(&self, event: WebhookEvent) {
        let endpoints = self.endpoints.read().await;
        for endpoint in endpoints.values() {
            if !endpoint.enabled {
                continue;
            }
            if !endpoint.events.is_empty()
                && !endpoint
                    .events
                    .contains(&format!("{:?}", std::mem::discriminant(&event)).to_lowercase())
            {
                continue;
            }

            // TODO: Implement actual webhook delivery with retries
            info!("Triggering webhook {} for event {:?}", endpoint.url, event);
        }
    }

    pub async fn add_endpoint(&self, endpoint: WebhookEndpoint) {
        self.endpoints
            .write()
            .await
            .insert(endpoint.id.clone(), endpoint);
    }

    pub async fn remove_endpoint(&self, id: &str) {
        self.endpoints.write().await.remove(id);
    }

    pub async fn list_endpoints(&self) -> Vec<WebhookEndpoint> {
        self.endpoints.read().await.values().cloned().collect()
    }
}
