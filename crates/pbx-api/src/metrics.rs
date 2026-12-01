//! Metrics export for Prometheus and OpenTelemetry

use metrics::{counter, gauge, histogram, set_global_recorder};
use metrics_exporter_prometheus::PrometheusBuilder;
use std::net::SocketAddr;
use tracing::info;

#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub prometheus_bind_addr: String,
    pub enable_otel: bool,
    pub otel_endpoint: Option<String>,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            prometheus_bind_addr: "0.0.0.0:9090".to_string(),
            enable_otel: false,
            otel_endpoint: None,
        }
    }
}

pub struct MetricsExporter {
    config: MetricsConfig,
}

impl MetricsExporter {
    pub fn new(config: MetricsConfig) -> Self {
        let addr: SocketAddr = config
            .prometheus_bind_addr
            .parse()
            .expect("Invalid bind address");
        let (recorder, _server) = PrometheusBuilder::new()
            .with_http_listener(addr)
            .build()
            .expect("Failed to build Prometheus exporter");
        // Install the recorder globally
        set_global_recorder(recorder).expect("Failed to set global recorder");

        info!(
            "Prometheus metrics exporter started on {}",
            config.prometheus_bind_addr
        );

        Self { config }
    }

    pub fn gather(&self) -> String {
        // With metrics 0.22 + metrics_exporter_prometheus 0.13,
        // the Prometheus handle is not directly accessible.
        // Metrics are exposed via the HTTP endpoint.
        String::new()
    }

    pub fn config(&self) -> &MetricsConfig {
        &self.config
    }
}

// Convenience macros for common metrics
pub mod macros {
    use crate::metrics::{counter, gauge, histogram};

    #[macro_export]
    macro_rules! inc_calls_total {
        ($direction:expr) => {
            counter!("calls_total", "direction" => $direction)
        };
    }

    #[macro_export]
    macro_rules! inc_calls_active {
        ($delta:expr) => {
            gauge!("calls_active", $delta as f64)
        };
    }

    #[macro_export]
    macro_rules! record_call_duration {
        ($duration_secs:expr) => {
            histogram!("call_duration_seconds", $duration_secs)
        };
    }

    #[macro_export]
    macro_rules! record_queue_wait_time {
        ($wait_secs:expr) => {
            histogram!("queue_wait_time_seconds", $wait_secs)
        };
    }

    #[macro_export]
    macro_rules! set_agents_online {
        ($count:expr) => {
            gauge!("agents_online", $count as f64)
        };
    }
}
