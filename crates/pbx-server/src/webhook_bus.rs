//! Bridge between the `pbx-core` event bus and outbound webhooks.
//!
//! Maps call lifecycle events to webhook payloads (call started, channel
//! state, call ended), builds a JSON CDR when a call terminates, and buffers
//! CDRs into batches for CDR push.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_api::{WebhookEvent, WebhookManager};
use pbx_core::events::Event;
use pbx_core::model::CallState;
use serde_json::{json, Value};
use tokio::sync::broadcast;
use tracing::{debug, warn};

#[derive(Default)]
struct CallTrace {
    from: String,
    to: String,
    started: Option<SystemTime>,
    answered: Option<SystemTime>,
}

pub struct WebhookDispatcher {
    cdr_batch_size: usize,
    cdr_buffer: Vec<Value>,
    calls: HashMap<String, CallTrace>,
}

impl WebhookDispatcher {
    pub fn new(cdr_batch_size: usize) -> Self {
        Self {
            cdr_batch_size: cdr_batch_size.max(1),
            cdr_buffer: Vec::new(),
            calls: HashMap::new(),
        }
    }

    /// Map one core event into zero or more webhook events.
    pub fn handle_event(&mut self, event: Event) -> Vec<WebhookEvent> {
        match event {
            Event::CallCreated(session) => {
                self.calls.insert(
                    session.call_id.clone(),
                    CallTrace {
                        from: session.from.clone(),
                        to: session.to.clone(),
                        started: Some(SystemTime::now()),
                        answered: None,
                    },
                );
                vec![WebhookEvent::CallStarted {
                    call_id: session.call_id,
                    from: session.from,
                    to: session.to,
                }]
            }
            Event::CallStateChanged { call_id, state } => self.handle_call_state(call_id, state),
            Event::DtmfReceived {
                call_id,
                digit,
                duration_ms,
                volume,
            } => vec![WebhookEvent::Custom {
                event: "dtmf_received".to_string(),
                data: json!({
                    "call_id": call_id,
                    "digit": digit.to_string(),
                    "duration_ms": duration_ms,
                    "volume": volume,
                }),
            }],
            Event::AiTranscript {
                call_id,
                session_id,
                text,
                is_final,
                confidence,
            } => vec![WebhookEvent::Custom {
                event: "ai_transcript".to_string(),
                data: json!({
                    "call_id": call_id,
                    "session_id": session_id,
                    "text": text,
                    "is_final": is_final,
                    "confidence": confidence,
                }),
            }],
            Event::AiInterrupted {
                call_id,
                session_id,
            } => vec![WebhookEvent::Custom {
                event: "ai_interrupted".to_string(),
                data: json!({
                    "call_id": call_id,
                    "session_id": session_id,
                }),
            }],
            other => {
                debug!(?other, "core event not mapped to webhook");
                Vec::new()
            }
        }
    }

    fn handle_call_state(&mut self, call_id: String, state: CallState) -> Vec<WebhookEvent> {
        let state_name = match state {
            CallState::Trying => "staging",
            CallState::Proceeding => "dialing",
            CallState::Ringing => "ringing",
            CallState::Established => "up",
            CallState::Terminated => "hangup",
        };
        let mut emitted = vec![WebhookEvent::ChannelStateChanged {
            call_id: call_id.clone(),
            state: state_name.to_string(),
        }];

        match state {
            CallState::Established => {
                if let Some(trace) = self.calls.get_mut(&call_id) {
                    trace.answered = Some(SystemTime::now());
                }
            }
            CallState::Terminated => {
                let ended = SystemTime::now();
                let trace = self.calls.remove(&call_id).unwrap_or_default();
                let started = trace.started.unwrap_or(ended);
                let duration_secs = ended
                    .duration_since(started)
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                let talk_secs = trace
                    .answered
                    .and_then(|answered| ended.duration_since(answered).ok())
                    .map(|duration| duration.as_secs())
                    .unwrap_or(0);
                emitted.push(WebhookEvent::CallEnded {
                    call_id: call_id.clone(),
                    duration_secs,
                    reason: "normal_clearing".to_string(),
                });
                let cdr = build_cdr(&call_id, &trace, started, ended, duration_secs, talk_secs);
                emitted.push(WebhookEvent::CdrGenerated {
                    call_id,
                    cdr: cdr.clone(),
                });
                self.cdr_buffer.push(cdr);
                if self.cdr_buffer.len() >= self.cdr_batch_size {
                    if let Some(batch) = self.flush_cdr_batch() {
                        emitted.push(batch);
                    }
                }
            }
            _ => {}
        }

        emitted
    }

    /// Flush buffered CDRs into a `CdrBatch` event, if any are waiting.
    pub fn flush_cdr_batch(&mut self) -> Option<WebhookEvent> {
        if self.cdr_buffer.is_empty() {
            return None;
        }
        let records = std::mem::take(&mut self.cdr_buffer);
        Some(WebhookEvent::CdrBatch { records })
    }
}

fn unix_secs(time: SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_secs())
}

fn build_cdr(
    call_id: &str,
    trace: &CallTrace,
    started: SystemTime,
    ended: SystemTime,
    duration_secs: u64,
    talk_secs: u64,
) -> Value {
    json!({
        "call_id": call_id,
        "from": trace.from,
        "to": trace.to,
        "direction": "inbound",
        "started_at": unix_secs(started),
        "answered_at": trace.answered.and_then(unix_secs),
        "ended_at": unix_secs(ended),
        "duration_secs": duration_secs,
        "talk_secs": talk_secs,
        "reason": "normal_clearing",
    })
}

/// Spawn the background pump that consumes core events and delivers webhook
/// events, flushing buffered CDRs on `flush_interval`.
pub fn spawn_event_pump(
    manager: Arc<WebhookManager>,
    mut dispatcher: WebhookDispatcher,
    mut events: broadcast::Receiver<Event>,
    flush_interval: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(flush_interval.max(Duration::from_millis(1)));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Ok(event) => {
                        for webhook_event in dispatcher.handle_event(event) {
                            let manager = manager.clone();
                            tokio::spawn(async move { manager.trigger(webhook_event).await; });
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "webhook event subscriber lagged");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                _ = ticker.tick() => {
                    if let Some(batch) = dispatcher.flush_cdr_batch() {
                        let manager = manager.clone();
                        tokio::spawn(async move { manager.trigger(batch).await; });
                    }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    use pbx_api::{WebhookConfig, WebhookEndpoint};
    use pbx_core::model::CallSession;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    #[test]
    fn maps_call_lifecycle_to_webhooks_and_cdr() {
        let mut dispatcher = WebhookDispatcher::new(10);

        let created = dispatcher.handle_event(Event::CallCreated(CallSession::new(
            "call-1".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        )));
        assert_eq!(created.len(), 1);
        assert!(matches!(
            &created[0],
            WebhookEvent::CallStarted { call_id, from, to }
                if call_id == "call-1" && from == "alice" && to == "bob"
        ));

        for (state, name) in [
            (CallState::Trying, "staging"),
            (CallState::Proceeding, "dialing"),
            (CallState::Ringing, "ringing"),
            (CallState::Established, "up"),
        ] {
            let events = dispatcher.handle_event(Event::CallStateChanged {
                call_id: "call-1".to_string(),
                state,
            });
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                WebhookEvent::ChannelStateChanged { call_id, state: got }
                    if call_id == "call-1" && got == name
            ));
        }

        let ended = dispatcher.handle_event(Event::CallStateChanged {
            call_id: "call-1".to_string(),
            state: CallState::Terminated,
        });
        assert_eq!(ended.len(), 3);
        assert!(matches!(
            &ended[0],
            WebhookEvent::ChannelStateChanged { state, .. } if state == "hangup"
        ));
        let duration = match &ended[1] {
            WebhookEvent::CallEnded {
                call_id,
                duration_secs,
                reason,
            } => {
                assert_eq!(call_id, "call-1");
                assert_eq!(reason, "normal_clearing");
                *duration_secs
            }
            other => panic!("expected CallEnded, got {other:?}"),
        };
        let cdr = match &ended[2] {
            WebhookEvent::CdrGenerated { call_id, cdr } => {
                assert_eq!(call_id, "call-1");
                cdr
            }
            other => panic!("expected CdrGenerated, got {other:?}"),
        };
        assert_eq!(cdr["call_id"], "call-1");
        assert_eq!(cdr["from"], "alice");
        assert_eq!(cdr["to"], "bob");
        assert_eq!(cdr["direction"], "inbound");
        assert_eq!(cdr["duration_secs"], duration);
        assert_eq!(cdr["reason"], "normal_clearing");
        assert!(cdr["started_at"].is_number());
        assert!(cdr["ended_at"].is_number());
        assert!(
            cdr["answered_at"].is_number(),
            "answered call records talk start"
        );
        assert_eq!(dispatcher.cdr_buffer.len(), 1, "CDR buffered for batch");
    }

    #[test]
    fn emits_cdr_batch_when_buffer_reaches_size() {
        let mut dispatcher = WebhookDispatcher::new(2);
        for call_id in ["call-1", "call-2"] {
            dispatcher.handle_event(Event::CallCreated(CallSession::new(
                call_id.to_string(),
                "alice".to_string(),
                "bob".to_string(),
            )));
            let ended = dispatcher.handle_event(Event::CallStateChanged {
                call_id: call_id.to_string(),
                state: CallState::Terminated,
            });
            if call_id == "call-1" {
                assert!(
                    !ended
                        .iter()
                        .any(|event| matches!(event, WebhookEvent::CdrBatch { .. })),
                    "batch waits for configured size"
                );
                assert_eq!(dispatcher.cdr_buffer.len(), 1);
            } else {
                let batch = ended
                    .iter()
                    .find_map(|event| match event {
                        WebhookEvent::CdrBatch { records } => Some(records),
                        _ => None,
                    })
                    .expect("second CDR flushes batch");
                assert_eq!(batch.len(), 2);
                assert_eq!(batch[0]["call_id"], "call-1");
                assert_eq!(batch[1]["call_id"], "call-2");
                assert!(dispatcher.cdr_buffer.is_empty());
            }
        }
    }

    #[test]
    fn flush_cdr_batch_returns_remaining_records() {
        let mut dispatcher = WebhookDispatcher::new(10);
        assert!(dispatcher.flush_cdr_batch().is_none());
        dispatcher.handle_event(Event::CallCreated(CallSession::new(
            "call-1".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        )));
        dispatcher.handle_event(Event::CallStateChanged {
            call_id: "call-1".to_string(),
            state: CallState::Terminated,
        });
        let batch = dispatcher.flush_cdr_batch().expect("flush emits batch");
        match batch {
            WebhookEvent::CdrBatch { records } => assert_eq!(records.len(), 1),
            other => panic!("expected CdrBatch, got {other:?}"),
        }
        assert!(dispatcher.flush_cdr_batch().is_none());
    }

    #[test]
    fn dtmf_maps_to_custom_event() {
        let mut dispatcher = WebhookDispatcher::new(10);
        let events = dispatcher.handle_event(Event::DtmfReceived {
            call_id: "call-1".to_string(),
            digit: '5',
            duration_ms: Some(160),
            volume: Some(8),
        });
        assert_eq!(events.len(), 1);
        match &events[0] {
            WebhookEvent::Custom { event, data } => {
                assert_eq!(event, "dtmf_received");
                assert_eq!(data["call_id"], "call-1");
                assert_eq!(data["digit"], "5");
                assert_eq!(data["duration_ms"], 160);
                assert_eq!(data["volume"], 8);
            }
            other => panic!("expected Custom, got {other:?}"),
        }
    }

    #[test]
    fn ai_transcript_maps_to_custom_event() {
        let mut dispatcher = WebhookDispatcher::new(10);
        let events = dispatcher.handle_event(Event::AiTranscript {
            call_id: "call-ai".to_string(),
            session_id: "session-1".to_string(),
            text: "halo".to_string(),
            is_final: true,
            confidence: 0.9,
        });
        assert_eq!(events.len(), 1);
        match &events[0] {
            WebhookEvent::Custom { event, data } => {
                assert_eq!(event, "ai_transcript");
                assert_eq!(data["call_id"], "call-ai");
                assert_eq!(data["session_id"], "session-1");
                assert_eq!(data["text"], "halo");
                assert_eq!(data["is_final"].as_bool(), Some(true));
                assert!((data["confidence"].as_f64().expect("confidence") - 0.9).abs() < 0.001);
            }
            other => panic!("expected Custom, got {other:?}"),
        }
    }

    #[test]
    fn ai_interrupted_maps_to_custom_event() {
        let mut dispatcher = WebhookDispatcher::new(10);
        let events = dispatcher.handle_event(Event::AiInterrupted {
            call_id: "call-ai".to_string(),
            session_id: "session-1".to_string(),
        });
        assert_eq!(events.len(), 1);
        match &events[0] {
            WebhookEvent::Custom { event, data } => {
                assert_eq!(event, "ai_interrupted");
                assert_eq!(data["call_id"], "call-ai");
                assert_eq!(data["session_id"], "session-1");
            }
            other => panic!("expected Custom, got {other:?}"),
        }
    }

    fn header_end(data: &[u8]) -> Option<usize> {
        data.windows(4).position(|window| window == b"\r\n\r\n")
    }

    fn content_length(headers: &[u8]) -> usize {
        String::from_utf8_lossy(headers)
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0)
    }

    async fn spawn_collector() -> (
        String,
        mpsc::UnboundedReceiver<Vec<u8>>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind collector");
        let addr = listener.local_addr().expect("collector addr");
        let (tx, rx) = mpsc::unbounded_channel();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut data = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    match socket.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => data.extend_from_slice(&buffer[..read]),
                    }
                    if let Some(index) = header_end(&data) {
                        if data.len() >= index + 4 + content_length(&data[..index]) {
                            break;
                        }
                    }
                }
                if let Some(index) = header_end(&data) {
                    let body = data[index + 4..].to_vec();
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    let _ = tx.send(body);
                }
            }
        });
        (format!("http://{addr}/hook"), rx, handle)
    }

    #[tokio::test]
    async fn event_pump_delivers_call_events_and_cdr() {
        let (url, mut rx, server) = spawn_collector().await;
        let manager = Arc::new(WebhookManager::new(WebhookConfig {
            endpoints: vec![WebhookEndpoint {
                id: "crm".to_string(),
                url,
                events: vec![],
                secret: Some("secret".to_string()),
                enabled: true,
            }],
            retry_attempts: 0,
            timeout_secs: 5,
            retry_backoff_ms: 0,
        }));
        let dispatcher = WebhookDispatcher::new(10);
        let (registry, events) = pbx_core::registry::Registry::new();
        let pump = spawn_event_pump(manager, dispatcher, events, Duration::from_secs(3600));

        registry.create_call(CallSession::new(
            "call-1".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        ));
        registry.set_call_state("call-1".to_string(), CallState::Established);
        registry.set_call_state("call-1".to_string(), CallState::Terminated);

        let mut kinds = BTreeSet::new();
        let mut cdr_seen = false;
        for _ in 0..5 {
            let body = tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("webhook request arrives")
                .expect("collector channel open");
            let payload: Value = serde_json::from_slice(&body).expect("JSON payload");
            let kind = payload["type"].as_str().unwrap_or_default().to_string();
            if kind == "channel_state_changed" {
                kinds.insert(format!(
                    "{}:{}",
                    kind,
                    payload["state"].as_str().unwrap_or_default()
                ));
            } else {
                if kind == "cdr_generated" {
                    assert_eq!(payload["cdr"]["call_id"], "call-1");
                    assert_eq!(payload["cdr"]["from"], "alice");
                    assert_eq!(payload["cdr"]["to"], "bob");
                    cdr_seen = true;
                }
                kinds.insert(kind);
            }
        }
        assert_eq!(
            kinds,
            BTreeSet::from([
                "call_started".to_string(),
                "channel_state_changed:up".to_string(),
                "channel_state_changed:hangup".to_string(),
                "call_ended".to_string(),
                "cdr_generated".to_string(),
            ])
        );
        assert!(cdr_seen, "CDR payload delivered");
        pump.abort();
        server.abort();
    }
}
