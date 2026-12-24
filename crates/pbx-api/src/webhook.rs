//! Webhook system for external integrations.
//!
//! Events and CDR batches are delivered as JSON `POST` requests. When an
//! endpoint has a `secret`, the body is signed with HMAC-SHA256 over
//! `"<unix-timestamp>.<body>"` and sent in `X-Rusterisk-Signature`
//! (`sha256=<hex>`). Failed deliveries (network error or non-2xx) are retried
//! up to `retry_attempts` times with exponential backoff.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::RwLock;
use tracing::{debug, warn};
use uuid::Uuid;

pub const HEADER_EVENT: &str = "X-Rusterisk-Event";
pub const HEADER_DELIVERY: &str = "X-Rusterisk-Delivery";
pub const HEADER_TIMESTAMP: &str = "X-Rusterisk-Timestamp";
pub const HEADER_SIGNATURE: &str = "X-Rusterisk-Signature";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    pub endpoints: Vec<WebhookEndpoint>,
    pub retry_attempts: u32,
    pub timeout_secs: u64,
    #[serde(default = "default_retry_backoff_ms")]
    pub retry_backoff_ms: u64,
}

fn default_retry_backoff_ms() -> u64 {
    250
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            endpoints: Vec::new(),
            retry_attempts: 3,
            timeout_secs: 10,
            retry_backoff_ms: default_retry_backoff_ms(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookEndpoint {
    pub id: String,
    pub url: String,
    /// Event names to deliver (e.g. `call_started`, `cdr_generated`); empty or
    /// `"*"` matches every event.
    pub events: Vec<String>,
    /// Optional HMAC secret; when set, deliveries are signed.
    pub secret: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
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
    ChannelStateChanged {
        call_id: String,
        state: String,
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
    CdrBatch {
        records: Vec<serde_json::Value>,
    },
    Custom {
        event: String,
        data: serde_json::Value,
    },
}

impl WebhookEvent {
    /// Stable event name used for endpoint filters and the `X-Rusterisk-Event`
    /// header.
    pub fn event_name(&self) -> &'static str {
        match self {
            WebhookEvent::CallStarted { .. } => "call_started",
            WebhookEvent::CallAnswered { .. } => "call_answered",
            WebhookEvent::CallEnded { .. } => "call_ended",
            WebhookEvent::ChannelStateChanged { .. } => "channel_state_changed",
            WebhookEvent::CallRecordingReady { .. } => "call_recording_ready",
            WebhookEvent::AgentStateChanged { .. } => "agent_state_changed",
            WebhookEvent::QueueStatsUpdated { .. } => "queue_stats_updated",
            WebhookEvent::CdrGenerated { .. } => "cdr_generated",
            WebhookEvent::CdrBatch { .. } => "cdr_batch",
            WebhookEvent::Custom { .. } => "custom",
        }
    }
}

/// Outcome of delivering an event to one endpoint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookDelivery {
    pub endpoint_id: String,
    pub url: String,
    pub attempts: u32,
    pub success: bool,
    pub status: Option<u16>,
    pub error: Option<String>,
}

/// Compute the raw HMAC-SHA256 digest of `message` under `secret`, hex encoded.
pub fn hmac_sha256_hex(secret: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut key = [0u8; BLOCK];
    if secret.len() > BLOCK {
        let digest = Sha256::digest(secret);
        key[..digest.len()].copy_from_slice(&digest);
    } else {
        key[..secret.len()].copy_from_slice(secret);
    }

    let mut ipad = [0x36u8; BLOCK];
    for (byte, key_byte) in ipad.iter_mut().zip(key.iter()) {
        *byte ^= key_byte;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(message);
    let inner_digest = inner.finalize();

    let mut opad = [0x5cu8; BLOCK];
    for (byte, key_byte) in opad.iter_mut().zip(key.iter()) {
        *byte ^= key_byte;
    }
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    hex::encode(outer.finalize())
}

/// Build the `X-Rusterisk-Signature` header value for a timestamped body.
pub fn sign_payload(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let mut message = format!("{timestamp}.").into_bytes();
    message.extend_from_slice(body);
    format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), &message))
}

/// Constant-time comparison of an expected signature header against a received
/// one.
pub fn verify_signature(secret: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let expected = sign_payload(secret, timestamp, body);
    expected.len() == header.len()
        && expected
            .bytes()
            .zip(header.bytes())
            .fold(0u8, |acc, (left, right)| acc | (left ^ right))
            == 0
}

fn unix_timestamp() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn matches_filter(filters: &[String], event_name: &str) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|filter| {
        let filter = filter.trim();
        filter == "*" || filter == event_name
    })
}

pub struct WebhookManager {
    config: WebhookConfig,
    client: reqwest::Client,
    endpoints: Arc<RwLock<HashMap<String, WebhookEndpoint>>>,
}

impl WebhookManager {
    pub fn new(config: WebhookConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .no_proxy()
            .build()
            .unwrap_or_else(|error| {
                warn!(%error, "failed to build webhook HTTP client; using default client");
                reqwest::Client::new()
            });

        let endpoints = config
            .endpoints
            .iter()
            .cloned()
            .map(|endpoint| (endpoint.id.clone(), endpoint))
            .collect();

        Self {
            config,
            client,
            endpoints: Arc::new(RwLock::new(endpoints)),
        }
    }

    /// Deliver `event` to every matching endpoint, retrying failures. Returns
    /// one delivery result per endpoint that matched.
    pub async fn deliver_event(&self, event: WebhookEvent) -> Vec<WebhookDelivery> {
        let event_name = event.event_name();
        let Ok(body) = serde_json::to_vec(&event) else {
            warn!(event = event_name, "failed to serialize webhook event");
            return Vec::new();
        };
        let timestamp = unix_timestamp();
        let matched: Vec<WebhookEndpoint> = {
            let endpoints = self.endpoints.read().await;
            endpoints
                .values()
                .filter(|endpoint| endpoint.enabled && matches_filter(&endpoint.events, event_name))
                .cloned()
                .collect()
        };

        let mut results = Vec::with_capacity(matched.len());
        for endpoint in matched {
            results.push(
                self.deliver_with_retry(&endpoint, event_name, &body, timestamp)
                    .await,
            );
        }
        results
    }

    /// Deliver an event to all matching endpoints and log the outcome.
    pub async fn trigger(&self, event: WebhookEvent) {
        let event_name = event.event_name();
        let results = self.deliver_event(event).await;
        for result in results {
            if result.success {
                debug!(
                    endpoint = %result.endpoint_id,
                    event = event_name,
                    attempts = result.attempts,
                    "webhook delivered"
                );
            } else {
                warn!(
                    endpoint = %result.endpoint_id,
                    event = event_name,
                    attempts = result.attempts,
                    status = ?result.status,
                    error = ?result.error,
                    "webhook delivery failed"
                );
            }
        }
    }

    async fn deliver_with_retry(
        &self,
        endpoint: &WebhookEndpoint,
        event_name: &str,
        body: &[u8],
        timestamp: i64,
    ) -> WebhookDelivery {
        let max_attempts = self.config.retry_attempts.saturating_add(1);
        let delivery_id = Uuid::new_v4().to_string();
        let signature = endpoint
            .secret
            .as_deref()
            .map(|secret| sign_payload(secret, timestamp, body));

        let mut attempts = 0u32;
        let (last_status, last_error) = loop {
            attempts += 1;
            let mut request = self
                .client
                .post(&endpoint.url)
                .header("Content-Type", "application/json")
                .header("User-Agent", "Rusterisk-Webhook/0.1")
                .header(HEADER_EVENT, event_name)
                .header(HEADER_DELIVERY, &delivery_id)
                .header(HEADER_TIMESTAMP, timestamp.to_string())
                .body(body.to_vec());
            if let Some(signature) = &signature {
                request = request.header(HEADER_SIGNATURE, signature);
            }

            let failure = match request.send().await {
                Ok(response) if response.status().is_success() => {
                    return WebhookDelivery {
                        endpoint_id: endpoint.id.clone(),
                        url: endpoint.url.clone(),
                        attempts,
                        success: true,
                        status: Some(response.status().as_u16()),
                        error: None,
                    };
                }
                Ok(response) => {
                    let status = response.status().as_u16();
                    (Some(status), Some(format!("HTTP {status}")))
                }
                Err(error) => (None, Some(error.to_string())),
            };

            if attempts >= max_attempts {
                break failure;
            }
            let shift = attempts.saturating_sub(1).min(16);
            let backoff = self.config.retry_backoff_ms.saturating_mul(1u64 << shift);
            if backoff > 0 {
                tokio::time::sleep(Duration::from_millis(backoff)).await;
            }
        };

        WebhookDelivery {
            endpoint_id: endpoint.id.clone(),
            url: endpoint.url.clone(),
            attempts,
            success: false,
            status: last_status,
            error: last_error,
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Mutex;

    use axum::body::Bytes;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use tokio::net::TcpListener;

    #[test]
    fn hmac_matches_rfc4231_vector() {
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn signature_covers_timestamp_and_body() {
        let body = br#"{"type":"call_started"}"#;
        let header = sign_payload("s3cret", 1_700_000_000, body);
        assert!(header.starts_with("sha256="));
        assert!(verify_signature("s3cret", 1_700_000_000, body, &header));
        assert!(!verify_signature("s3cret", 1_700_000_001, body, &header));
        assert!(!verify_signature("wrong", 1_700_000_000, body, &header));
        assert!(!verify_signature(
            "s3cret",
            1_700_000_000,
            br#"{"type":"call_ended"}"#,
            &header
        ));
    }

    #[test]
    fn event_names_match_serialized_type() {
        let events = [
            (
                WebhookEvent::CallStarted {
                    call_id: "c1".to_string(),
                    from: "alice".to_string(),
                    to: "bob".to_string(),
                },
                "call_started",
            ),
            (
                WebhookEvent::ChannelStateChanged {
                    call_id: "c1".to_string(),
                    state: "ringing".to_string(),
                },
                "channel_state_changed",
            ),
            (
                WebhookEvent::CdrBatch {
                    records: Vec::new(),
                },
                "cdr_batch",
            ),
        ];
        for (event, name) in events {
            assert_eq!(event.event_name(), name);
            let value = serde_json::to_value(&event).expect("serializes");
            assert_eq!(value.get("type").and_then(|v| v.as_str()), Some(name));
        }
    }

    #[test]
    fn filters_match_exact_and_wildcard() {
        assert!(matches_filter(&[], "call_started"));
        assert!(matches_filter(&["*".to_string()], "call_started"));
        assert!(matches_filter(
            &["call_started".to_string(), "cdr_generated".to_string()],
            "call_started"
        ));
        assert!(!matches_filter(&["call_ended".to_string()], "call_started"));
    }

    #[derive(Clone, Default)]
    struct Collector {
        attempts: Arc<AtomicU32>,
        failures: u32,
        requests: Arc<Mutex<Vec<CapturedRequest>>>,
    }

    struct CapturedRequest {
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn handle_webhook(
        State(collector): State<Collector>,
        headers: HeaderMap,
        body: Bytes,
    ) -> StatusCode {
        let attempt = collector.attempts.fetch_add(1, Ordering::SeqCst) + 1;
        let headers = headers
            .iter()
            .filter_map(|(name, value)| {
                value
                    .to_str()
                    .ok()
                    .map(|value| (name.as_str().to_ascii_lowercase(), value.to_string()))
            })
            .collect();
        collector
            .requests
            .lock()
            .expect("requests lock")
            .push(CapturedRequest {
                headers,
                body: body.to_vec(),
            });
        if attempt <= collector.failures {
            StatusCode::INTERNAL_SERVER_ERROR
        } else {
            StatusCode::OK
        }
    }

    async fn spawn_collector(failures: u32) -> (String, Collector, tokio::task::JoinHandle<()>) {
        let collector = Collector {
            failures,
            ..Collector::default()
        };
        let app = Router::new()
            .route("/hook", post(handle_webhook))
            .with_state(collector.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind collector");
        let addr = listener.local_addr().expect("collector addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}/hook"), collector, handle)
    }

    #[tokio::test]
    async fn retries_failed_delivery_and_signs_payload() {
        let (url, collector, server) = spawn_collector(2).await;
        let manager = WebhookManager::new(WebhookConfig {
            endpoints: vec![WebhookEndpoint {
                id: "crm".to_string(),
                url,
                events: vec![],
                secret: Some("whsec-test".to_string()),
                enabled: true,
            }],
            retry_attempts: 2,
            timeout_secs: 5,
            retry_backoff_ms: 0,
        });
        let event = WebhookEvent::CallStarted {
            call_id: "call-1".to_string(),
            from: "alice".to_string(),
            to: "bob".to_string(),
        };
        let results = manager.deliver_event(event).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].success, "third attempt succeeds");
        assert_eq!(results[0].attempts, 3);
        assert_eq!(results[0].status, Some(200));
        assert_eq!(collector.attempts.load(Ordering::SeqCst), 3);

        let requests = collector.requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 3);
        let request = &requests[0];
        assert_eq!(
            request.headers.get("x-rusterisk-event").map(String::as_str),
            Some("call_started")
        );
        assert!(request.headers.contains_key("x-rusterisk-delivery"));
        let timestamp = request
            .headers
            .get("x-rusterisk-timestamp")
            .expect("timestamp header")
            .parse::<i64>()
            .expect("timestamp number");
        let signature = request
            .headers
            .get("x-rusterisk-signature")
            .expect("signature header");
        assert!(
            verify_signature("whsec-test", timestamp, &request.body, signature),
            "signature covers timestamp and body"
        );
        let body: serde_json::Value = serde_json::from_slice(&request.body).expect("JSON body");
        assert_eq!(body["type"], "call_started");
        assert_eq!(body["call_id"], "call-1");
        let delivery_ids: Vec<&str> = requests
            .iter()
            .filter_map(|item| item.headers.get("x-rusterisk-delivery"))
            .map(String::as_str)
            .collect();
        assert!(
            delivery_ids.windows(2).all(|pair| pair[0] == pair[1]),
            "retries reuse the same delivery id"
        );
        server.abort();
    }

    #[tokio::test]
    async fn trigger_respects_event_filters() {
        let (url, collector, server) = spawn_collector(0).await;
        let manager = WebhookManager::new(WebhookConfig {
            endpoints: vec![
                WebhookEndpoint {
                    id: "ended-only".to_string(),
                    url: url.clone(),
                    events: vec!["call_ended".to_string()],
                    secret: None,
                    enabled: true,
                },
                WebhookEndpoint {
                    id: "disabled".to_string(),
                    url: url.clone(),
                    events: vec!["*".to_string()],
                    secret: None,
                    enabled: false,
                },
            ],
            retry_attempts: 0,
            timeout_secs: 5,
            retry_backoff_ms: 0,
        });
        manager
            .trigger(WebhookEvent::CallStarted {
                call_id: "call-2".to_string(),
                from: "alice".to_string(),
                to: "bob".to_string(),
            })
            .await;
        assert_eq!(collector.attempts.load(Ordering::SeqCst), 0);

        manager
            .trigger(WebhookEvent::CallEnded {
                call_id: "call-2".to_string(),
                duration_secs: 12,
                reason: "normal_clearing".to_string(),
            })
            .await;
        assert_eq!(collector.attempts.load(Ordering::SeqCst), 1);
        let requests = collector.requests.lock().expect("requests lock");
        assert_eq!(requests.len(), 1);
        assert!(requests[0].headers.get("x-rusterisk-signature").is_none());
        server.abort();
    }

    #[tokio::test]
    async fn failed_delivery_stops_after_retry_budget() {
        let (url, collector, server) = spawn_collector(5).await;
        let manager = WebhookManager::new(WebhookConfig {
            endpoints: vec![WebhookEndpoint {
                id: "down".to_string(),
                url,
                events: vec![],
                secret: None,
                enabled: true,
            }],
            retry_attempts: 1,
            timeout_secs: 5,
            retry_backoff_ms: 0,
        });
        let results = manager
            .deliver_event(WebhookEvent::CallEnded {
                call_id: "call-3".to_string(),
                duration_secs: 1,
                reason: "normal_clearing".to_string(),
            })
            .await;
        assert_eq!(results.len(), 1);
        assert!(!results[0].success);
        assert_eq!(results[0].attempts, 2);
        assert_eq!(results[0].status, Some(500));
        assert_eq!(collector.attempts.load(Ordering::SeqCst), 2);
        server.abort();
    }
}
