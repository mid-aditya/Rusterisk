//! Bridges core AI transcript events into WebSocket console events.

use pbx_api::WsEvent;
use pbx_core::events::Event;
use tokio::sync::broadcast;
use tracing::warn;

pub fn spawn_ws_event_pump(
    tx: broadcast::Sender<WsEvent>,
    mut events: broadcast::Receiver<Event>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(Event::AiTranscript {
                    call_id,
                    session_id,
                    text,
                    is_final,
                    confidence,
                }) => {
                    let _ = tx.send(WsEvent::Transcript {
                        call_id,
                        session_id,
                        text,
                        is_final,
                        confidence,
                    });
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "ws event subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn maps_ai_transcript_events_to_ws_events() {
        let (ws_tx, mut ws_rx) = broadcast::channel(8);
        let (core_tx, core_rx) = broadcast::channel(8);
        let pump = spawn_ws_event_pump(ws_tx, core_rx);
        let _ = core_tx.send(Event::AiTranscript {
            call_id: "call-live".to_string(),
            session_id: "session-1".to_string(),
            text: "hello live".to_string(),
            is_final: true,
            confidence: 0.8,
        });
        let event = tokio::time::timeout(Duration::from_secs(1), ws_rx.recv())
            .await
            .expect("ws event timeout")
            .expect("ws event");
        match event {
            WsEvent::Transcript {
                call_id,
                session_id,
                text,
                is_final,
                confidence,
            } => {
                assert_eq!(call_id, "call-live");
                assert_eq!(session_id, "session-1");
                assert_eq!(text, "hello live");
                assert!(is_final);
                assert!((confidence - 0.8).abs() < 0.001);
            }
            other => panic!("expected Transcript, got {other:?}"),
        }
        pump.abort();
    }
}
