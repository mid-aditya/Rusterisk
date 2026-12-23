//! HTTP routing webhook: ask an external service where to send a call.
//!
//! The PBX POSTs call metadata as JSON and expects a tagged action response
//! (`dial`, `playback`, `hangup`, `dialplan`, `continue`). Transport failures
//! and invalid responses are reported as errors so the caller can fall back to
//! the dialplan.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct WebhookRouterConfig {
    pub url: String,
    pub timeout: Duration,
}

impl WebhookRouterConfig {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            timeout: Duration::from_secs(2),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

#[derive(Debug, Error)]
pub enum RouterError {
    #[error("routing webhook request failed: {0}")]
    Request(String),
    #[error("routing webhook returned status {status}")]
    Status { status: u16 },
    #[error("routing webhook response invalid: {0}")]
    Decode(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteWebhookRequest {
    pub call_id: String,
    pub from: String,
    pub to: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum RouteWebhookResponse {
    Dial {
        #[serde(default)]
        destination: String,
        #[serde(default)]
        record: Option<String>,
    },
    Playback {
        #[serde(default)]
        files: Vec<String>,
        #[serde(default)]
        record: Option<String>,
    },
    Hangup {
        #[serde(default)]
        code: Option<u16>,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        cause: Option<u16>,
    },
    Dialplan,
    Continue,
}

pub struct WebhookRouter {
    url: String,
    client: reqwest::Client,
}

impl WebhookRouter {
    pub fn new(config: WebhookRouterConfig) -> Result<Self, RouterError> {
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .no_proxy()
            .build()
            .map_err(|error| RouterError::Request(error.to_string()))?;
        Ok(Self {
            url: config.url,
            client,
        })
    }

    pub async fn fetch_route(
        &self,
        request: &RouteWebhookRequest,
    ) -> Result<RouteWebhookResponse, RouterError> {
        let response = self
            .client
            .post(&self.url)
            .json(request)
            .send()
            .await
            .map_err(|error| RouterError::Request(error.to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(RouteWebhookResponse::Continue);
        }
        if !status.is_success() {
            return Err(RouterError::Status {
                status: status.as_u16(),
            });
        }
        let text = response
            .text()
            .await
            .map_err(|error| RouterError::Decode(error.to_string()))?;
        if text.trim().is_empty() {
            return Ok(RouteWebhookResponse::Continue);
        }
        serde_json::from_str(&text).map_err(|error| RouterError::Decode(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_route_actions() {
        let dial: RouteWebhookResponse =
            serde_json::from_str(r#"{"action":"dial","destination":"bob","record":"c.wav"}"#)
                .expect("dial response");
        assert_eq!(
            dial,
            RouteWebhookResponse::Dial {
                destination: "bob".to_string(),
                record: Some("c.wav".to_string()),
            }
        );
        let playback: RouteWebhookResponse =
            serde_json::from_str(r#"{"action":"playback","files":["welcome"]}"#)
                .expect("playback response");
        assert_eq!(
            playback,
            RouteWebhookResponse::Playback {
                files: vec!["welcome".to_string()],
                record: None,
            }
        );
        let hangup: RouteWebhookResponse =
            serde_json::from_str(r#"{"action":"hangup","code":486,"reason":"Busy Here"}"#)
                .expect("hangup response");
        assert_eq!(
            hangup,
            RouteWebhookResponse::Hangup {
                code: Some(486),
                reason: Some("Busy Here".to_string()),
                cause: None,
            }
        );
        let passthrough: RouteWebhookResponse =
            serde_json::from_str(r#"{"action":"dialplan"}"#).expect("dialplan response");
        assert_eq!(passthrough, RouteWebhookResponse::Dialplan);
    }

    #[test]
    fn serializes_request_metadata() {
        let request = RouteWebhookRequest {
            call_id: "call-1".to_string(),
            from: "alice".to_string(),
            to: "500".to_string(),
            context: Some("internal".to_string()),
        };
        let value = serde_json::to_value(&request).expect("json");
        assert_eq!(value["call_id"], "call-1");
        assert_eq!(value["from"], "alice");
        assert_eq!(value["to"], "500");
        assert_eq!(value["context"], "internal");
    }
}
