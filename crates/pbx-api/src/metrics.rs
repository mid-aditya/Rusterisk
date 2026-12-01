//! Metrics export for Prometheus and OpenTelemetry

use metrics::{counter, gauge, histogram};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use std::sync::Arc;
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
    prometheus_handle: Option<PrometheusHandle>,
}

impl MetricsExporter {
    pub fn new(config: MetricsConfig) -> Self {
        let addr = config
            .prometheus_bind_addr
            .parse()
            .expect("Invalid bind address");
        let addr = config
            .prometheus_bind_addr
            .parse()
            .expect("Invalid bind address");
        let (recorder, _server) = PrometheusBuilder::new()
            .with_http_listener(addr)
            .build()
            .expect("Failed to build Prometheus exporter");
        // Install the recorder globally
        metrics::set_boxed_recorder(Box::new(recorder)).expect("Failed to set global recorder");

        info!(
            "Prometheus metrics exporter started on {}",
            config.prometheus_bind_addr
        );

        Self {
            config,
            prometheus_handle: Some(prometheus_handle),
        }
    }

    pub fn gather(&self) -> String {
        self.prometheus_handle
            .as_ref()
            .map(|h| h.render())
            .unwrap_or_default()
    }

    pub fn handle(&self) -> Option<&PrometheusHandle> {
        self.prometheus_handle.as_ref()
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
