//! Prometheus metrics export backed by a `metrics` recorder.

use std::net::SocketAddr;
use std::sync::OnceLock;

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use tracing::{info, warn};

static INSTALLED_HANDLE: OnceLock<PrometheusHandle> = OnceLock::new();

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
    handle: PrometheusHandle,
}

impl MetricsExporter {
    /// Install the global Prometheus recorder (once per process) and return a
    /// renderer handle. Safe to call multiple times.
    pub fn new(config: MetricsConfig) -> Self {
        let handle = INSTALLED_HANDLE
            .get_or_init(|| {
                let recorder = PrometheusBuilder::new().build_recorder();
                let handle = recorder.handle();
                if metrics::set_global_recorder(recorder).is_err() {
                    warn!("global metrics recorder was already installed");
                }
                handle
            })
            .clone();
        info!(bind = %config.prometheus_bind_addr, "Prometheus metrics exporter ready");
        Self { config, handle }
    }

    /// Render all recorded metrics in Prometheus text exposition format.
    pub fn render(&self) -> String {
        self.handle.render()
    }

    /// Historical alias kept for callers expecting the old API.
    pub fn gather(&self) -> String {
        self.render()
    }

    pub fn config(&self) -> &MetricsConfig {
        &self.config
    }

    /// HTTP router exposing `GET /metrics`.
    pub fn router(&self) -> axum::Router {
        let handle = self.handle.clone();
        axum::Router::new().route(
            "/metrics",
            axum::routing::get(move || {
                let handle = handle.clone();
                async move {
                    (
                        [(
                            axum::http::header::CONTENT_TYPE,
                            "text/plain; version=0.0.4",
                        )],
                        handle.render(),
                    )
                }
            }),
        )
    }

    /// Bind a standalone Prometheus HTTP listener and serve `GET /metrics`.
    pub async fn serve_http(
        &self,
        bind_addr: &str,
    ) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = tokio::net::TcpListener::bind(bind_addr).await?;
        let addr = listener.local_addr()?;
        let app = self.router();
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, app).await {
                warn!(%error, "Prometheus metrics server stopped");
            }
        });
        Ok((addr, task))
    }
}

// Convenience macros for common metrics
pub mod macros {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn exporter() -> MetricsExporter {
        MetricsExporter::new(MetricsConfig::default())
    }

    #[test]
    fn render_contains_registered_counters_and_gauges() {
        let exporter = exporter();
        metrics::counter!("rusterisk_test_events_total").increment(3);
        metrics::gauge!("rusterisk_test_active").set(7.0);
        let rendered = exporter.render();
        assert!(
            rendered.contains("rusterisk_test_events_total"),
            "counter missing from render:\n{rendered}"
        );
        assert!(rendered.contains("rusterisk_test_active"));
        let gathered = exporter.gather();
        assert!(gathered.contains("rusterisk_test_events_total"));
        assert!(gathered.contains("rusterisk_test_active"));
    }

    #[tokio::test]
    async fn standalone_http_listener_serves_metrics() {
        let exporter = exporter();
        metrics::counter!("rusterisk_test_http_total").increment(1);
        let (addr, handle) = exporter
            .serve_http("127.0.0.1:0")
            .await
            .expect("bind metrics server");
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("http client");
        let response = client
            .get(format!("http://{addr}/metrics"))
            .send()
            .await
            .expect("metrics request");
        assert_eq!(response.status(), 200);
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(content_type.starts_with("text/plain"));
        let body = response.text().await.expect("metrics body");
        assert!(body.contains("rusterisk_test_http_total"));
        handle.abort();
    }
}
