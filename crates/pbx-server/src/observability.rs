//! Prometheus counters/gauges and OpenTelemetry spans derived from core events.

use std::collections::HashMap;
use std::time::Instant;

use metrics::{counter, gauge, histogram};
use pbx_api::telemetry::record_span;
use pbx_core::events::Event;
use pbx_core::model::CallState;
use tokio::sync::broadcast;
use tracing::warn;

pub fn spawn_metrics_pump(mut events: broadcast::Receiver<Event>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut active_calls: i64 = 0;
        let mut endpoints: i64 = 0;
        let mut call_started: HashMap<String, Instant> = HashMap::new();
        loop {
            match events.recv().await {
                Ok(Event::CallCreated(session)) => {
                    active_calls += 1;
                    call_started.insert(session.call_id.clone(), Instant::now());
                    counter!("rusterisk_calls_total").increment(1);
                    gauge!("rusterisk_calls_active").set(active_calls as f64);
                    record_span(
                        "call.created",
                        &[
                            ("call_ref", session.call_id.clone()),
                            ("from", session.from.clone()),
                            ("to", session.to.clone()),
                        ],
                    );
                }
                Ok(Event::CallStateChanged { call_id, state }) => {
                    if state == CallState::Terminated {
                        active_calls = (active_calls - 1).max(0);
                        gauge!("rusterisk_calls_active").set(active_calls as f64);
                        counter!("rusterisk_calls_terminated_total").increment(1);
                        if let Some(started) = call_started.remove(&call_id) {
                            histogram!("rusterisk_call_duration_seconds")
                                .record(started.elapsed().as_secs_f64());
                        }
                    }
                    record_span(
                        "call.state",
                        &[("call_ref", call_id), ("state", format!("{state:?}"))],
                    );
                }
                Ok(Event::EndpointRegistered(binding)) => {
                    endpoints += 1;
                    counter!("rusterisk_registrations_total").increment(1);
                    gauge!("rusterisk_endpoints_registered").set(endpoints as f64);
                    record_span("endpoint.registered", &[("aor", binding.aor)]);
                }
                Ok(Event::EndpointUnregistered { aor }) => {
                    endpoints = (endpoints - 1).max(0);
                    gauge!("rusterisk_endpoints_registered").set(endpoints as f64);
                    counter!("rusterisk_unregistrations_total").increment(1);
                    record_span("endpoint.unregistered", &[("aor", aor)]);
                }
                Ok(Event::DtmfReceived { call_id, digit, .. }) => {
                    counter!("rusterisk_dtmf_total").increment(1);
                    record_span(
                        "call.dtmf",
                        &[("call_ref", call_id), ("digit", digit.to_string())],
                    );
                }
                Ok(Event::RecordingStarted {
                    call_id,
                    path,
                    mode,
                }) => {
                    counter!("rusterisk_recordings_total").increment(1);
                    record_span(
                        "recording.started",
                        &[("call_ref", call_id), ("path", path), ("mode", mode)],
                    );
                }
                Ok(Event::AiTranscript {
                    call_id,
                    is_final,
                    confidence,
                    text,
                    ..
                }) => {
                    counter!("rusterisk_ai_transcripts_total").increment(1);
                    record_span(
                        "ai.transcript",
                        &[
                            ("call_ref", call_id),
                            ("is_final", is_final.to_string()),
                            ("confidence", confidence.to_string()),
                            ("text_len", text.len().to_string()),
                        ],
                    );
                }
                Ok(Event::AiInterrupted {
                    call_id,
                    session_id,
                }) => {
                    counter!("rusterisk_ai_interruptions_total").increment(1);
                    record_span(
                        "ai.interrupted",
                        &[("call_ref", call_id), ("session_id", session_id)],
                    );
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "metrics event subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{Duration, SystemTime};

    use pbx_api::{MetricsConfig, MetricsExporter};
    use pbx_core::model::{CallSession, Transport};
    use pbx_core::registry::Registry;

    use super::*;

    fn binding(aor: &str) -> pbx_core::ContactBinding {
        pbx_core::ContactBinding {
            aor: aor.to_string(),
            contact: format!("<sip:{aor}@127.0.0.1:5060>"),
            transport: Transport::Udp,
            source: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5060),
            expires: 300,
            registered_at: SystemTime::now(),
        }
    }

    #[tokio::test]
    async fn metrics_pump_records_calls_registrations_and_dtmf() {
        let exporter = MetricsExporter::new(MetricsConfig::default());
        let (registry, events) = Registry::new();
        let pump = spawn_metrics_pump(events);

        registry.register(binding("alice")).expect("register alice");
        registry.create_call(CallSession::new(
            "call-metrics-1".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        ));
        registry.set_call_state("call-metrics-1".to_string(), CallState::Established);
        registry.send_event(Event::DtmfReceived {
            call_id: "call-metrics-1".to_string(),
            digit: '5',
            duration_ms: Some(160),
            volume: None,
        });
        registry.set_call_state("call-metrics-1".to_string(), CallState::Terminated);

        let mut rendered = String::new();
        for _ in 0..100 {
            rendered = exporter.render();
            if rendered.contains("rusterisk_calls_total")
                && rendered.contains("rusterisk_registrations_total")
                && rendered.contains("rusterisk_dtmf_total")
                && rendered.contains("rusterisk_calls_terminated_total")
                && rendered.contains("rusterisk_call_duration_seconds")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            rendered.contains("rusterisk_calls_total"),
            "calls counter missing:\n{rendered}"
        );
        assert!(rendered.contains("rusterisk_calls_active"));
        assert!(rendered.contains("rusterisk_registrations_total"));
        assert!(rendered.contains("rusterisk_dtmf_total"));
        assert!(rendered.contains("rusterisk_calls_terminated_total"));
        assert!(rendered.contains("rusterisk_call_duration_seconds"));
        pump.abort();
    }
}
