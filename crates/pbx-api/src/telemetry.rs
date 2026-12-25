//! OpenTelemetry trace export over OTLP/tonic.
//!
//! When enabled with an OTLP endpoint, spans recorded through [`record_span`]
//! are batched and exported to the collector. When disabled (or if no provider
//! was installed), span recording is a cheap no-op through the global tracer.

use opentelemetry::global;
use opentelemetry::trace::{Span, Tracer};
use opentelemetry::KeyValue;
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::runtime::Tokio;
use opentelemetry_sdk::trace::TracerProvider;
use tracing::{info, warn};

pub struct Telemetry {
    provider: Option<TracerProvider>,
    endpoint: Option<String>,
}

impl Telemetry {
    pub fn init(enable: bool, endpoint: Option<&str>) -> Result<Self, String> {
        if !enable {
            return Ok(Self {
                provider: None,
                endpoint: None,
            });
        }
        let endpoint = endpoint
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                "OpenTelemetry is enabled but metrics.otel_endpoint is not set".to_string()
            })?;
        let exporter = SpanExporter::builder()
            .with_tonic()
            .with_endpoint(endpoint)
            .build()
            .map_err(|error| format!("failed to build OTLP span exporter: {error}"))?;
        let provider = TracerProvider::builder()
            .with_batch_exporter(exporter, Tokio)
            .build();
        global::set_tracer_provider(provider.clone());
        info!(endpoint = %endpoint, "OpenTelemetry OTLP trace export enabled");
        Ok(Self {
            provider: Some(provider),
            endpoint: Some(endpoint.to_string()),
        })
    }

    pub fn enabled(&self) -> bool {
        self.provider.is_some()
    }

    pub fn endpoint(&self) -> Option<&str> {
        self.endpoint.as_deref()
    }

    pub fn shutdown(&self) {
        if let Some(provider) = &self.provider {
            if let Err(error) = provider.shutdown() {
                warn!(%error, "OpenTelemetry provider shutdown failed");
            }
        }
    }
}

/// Record a completed span with string attributes via the global tracer.
pub fn record_span(name: &'static str, attributes: &[(&'static str, String)]) {
    let tracer = global::tracer("rusterisk");
    let mut span = tracer.start(name);
    if !attributes.is_empty() {
        span.set_attributes(
            attributes
                .iter()
                .map(|(key, value)| KeyValue::new(*key, value.clone()))
                .collect::<Vec<_>>(),
        );
    }
    span.end();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_telemetry_is_noop_and_requires_endpoint_when_enabled() {
        let disabled = Telemetry::init(false, None).expect("disabled init");
        assert!(!disabled.enabled());
        assert_eq!(disabled.endpoint(), None);
        record_span("test.noop", &[("k", "v".to_string())]);
        disabled.shutdown();

        let error = match Telemetry::init(true, None) {
            Err(error) => error,
            Ok(_) => panic!("endpoint must be required"),
        };
        assert!(error.contains("otel_endpoint"));
        let error = match Telemetry::init(true, Some("   ")) {
            Err(error) => error,
            Ok(_) => panic!("blank endpoint must be rejected"),
        };
        assert!(error.contains("otel_endpoint"));
    }
}
