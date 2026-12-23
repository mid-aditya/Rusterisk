//! JSON call-control commands executed over the WebSocket control server.

use std::sync::Arc;

use pbx_sip::{CallControlError, OriginateOutcome, Outbound, SipHandler};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::mpsc;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ControlResponse {
    pub fn ok(id: Option<String>, call_id: Option<String>, result: Option<Value>) -> Self {
        Self {
            id,
            ok: true,
            call_id,
            result,
            error: None,
        }
    }

    pub fn error(id: Option<String>, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            call_id: None,
            result: None,
            error: Some(message.into()),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("unknown command: {0}")]
    UnknownCommand(String),
    #[error("invalid parameters: {0}")]
    BadParams(String),
    #[error(transparent)]
    Control(#[from] CallControlError),
}

#[derive(Debug, Deserialize)]
struct OriginateParams {
    from: String,
    to: String,
}

#[derive(Debug, Deserialize)]
struct BridgeParams {
    call_id: String,
    #[serde(alias = "other_call_id", alias = "to_call_id")]
    target_call_id: String,
}

#[derive(Debug, Deserialize)]
struct TransferParams {
    call_id: String,
    target: String,
    #[serde(default)]
    leg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct HoldParams {
    call_id: String,
    #[serde(default)]
    leg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PlayParams {
    call_id: String,
    file: String,
    #[serde(default)]
    leg: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecordParams {
    call_id: String,
    file: String,
    #[serde(default)]
    mode: Option<String>,
}

fn parse_request(text: &str) -> Result<(Option<String>, String, Value), ControlError> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| ControlError::InvalidRequest(error.to_string()))?;
    let object = value
        .as_object()
        .ok_or_else(|| ControlError::InvalidRequest("request must be a JSON object".into()))?;
    let id = object.get("id").and_then(Value::as_str).map(str::to_string);
    let command = object
        .get("command")
        .or_else(|| object.get("action"))
        .or_else(|| object.get("type"))
        .and_then(Value::as_str)
        .ok_or_else(|| ControlError::InvalidRequest("missing command".into()))?
        .to_ascii_lowercase();
    Ok((id, command, value))
}

pub struct CallController {
    handler: Arc<SipHandler>,
    outbound: mpsc::UnboundedSender<Outbound>,
}

impl CallController {
    pub fn new(handler: Arc<SipHandler>, outbound: mpsc::UnboundedSender<Outbound>) -> Self {
        Self { handler, outbound }
    }

    pub fn handler(&self) -> &Arc<SipHandler> {
        &self.handler
    }

    /// Handle one JSON control command and produce a JSON response value.
    pub async fn handle_json(&self, text: &str) -> ControlResponse {
        let (id, command, value) = match parse_request(text) {
            Ok(parsed) => parsed,
            Err(error) => return ControlResponse::error(None, error.to_string()),
        };
        match self.dispatch(&command, value).await {
            Ok((call_id, result)) => ControlResponse::ok(id, call_id, result),
            Err(error) => ControlResponse::error(id, error.to_string()),
        }
    }

    async fn dispatch(
        &self,
        command: &str,
        value: Value,
    ) -> Result<(Option<String>, Option<Value>), ControlError> {
        match command {
            "originate" => {
                let params: OriginateParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                let OriginateOutcome { call_id, outbound } = self
                    .handler
                    .control_originate(&params.from, &params.to)
                    .await?;
                self.send_outbound(outbound);
                Ok((Some(call_id), Some(json!({ "state": "calling" }))))
            }
            "bridge" => {
                let params: BridgeParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                self.handler
                    .control_bridge(&params.call_id, &params.target_call_id)?;
                Ok((
                    Some(params.call_id),
                    Some(json!({ "bridged_to": params.target_call_id })),
                ))
            }
            "transfer" => {
                let params: TransferParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                let outbound = self.handler.control_transfer(
                    &params.call_id,
                    &params.target,
                    params.leg.as_deref(),
                )?;
                self.send_outbound(outbound);
                Ok((
                    Some(params.call_id),
                    Some(json!({ "target": params.target })),
                ))
            }
            "hold" | "unhold" => {
                let params: HoldParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                let hold = command == "hold";
                let outbound =
                    self.handler
                        .control_hold(&params.call_id, params.leg.as_deref(), hold)?;
                self.send_outbound(outbound);
                Ok((Some(params.call_id), Some(json!({ "held": hold }))))
            }
            "play" => {
                let params: PlayParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                self.handler
                    .control_play(&params.call_id, &params.file, params.leg.as_deref())?;
                Ok((
                    Some(params.call_id),
                    Some(json!({ "playing": params.file })),
                ))
            }
            "record" => {
                let params: RecordParams = serde_json::from_value(value)
                    .map_err(|error| ControlError::BadParams(error.to_string()))?;
                self.handler.control_record(
                    &params.call_id,
                    &params.file,
                    params.mode.as_deref().unwrap_or("mono"),
                )?;
                Ok((
                    Some(params.call_id),
                    Some(json!({ "recording": params.file })),
                ))
            }
            other => Err(ControlError::UnknownCommand(other.to_string())),
        }
    }

    fn send_outbound(&self, outbound: Vec<Outbound>) {
        for item in outbound {
            debug!(addr = %item.addr, bytes = item.bytes.len(), "control outbound");
            let _ = self.outbound.send(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_command_envelope_with_aliases() {
        let (id, command, value) =
            parse_request(r#"{"id":"1","action":"hold","call_id":"c1"}"#).expect("parses");
        assert_eq!(id.as_deref(), Some("1"));
        assert_eq!(command, "hold");
        assert_eq!(value["call_id"], "c1");
        let (_, command, _) =
            parse_request(r#"{"type":"ORIGINATE","from":"a","to":"b"}"#).expect("parses alias");
        assert_eq!(command, "originate");
    }

    #[test]
    fn rejects_missing_command_and_invalid_json() {
        assert!(parse_request("not-json").is_err());
        assert!(parse_request(r#"{"call_id":"c1"}"#).is_err());
        assert!(parse_request(r#"["array"]"#).is_err());
    }
}
