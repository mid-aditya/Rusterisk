//! External Control Plane API for the PBX.
//!
//! This module provides:
//! - REST API (axum) for call control, queue management, configuration
//! - WebSocket for real-time events (call state, queue stats, agent status)
//! - gRPC (tonic) for high-performance internal communication
//! - Webhook system for external integrations (CRM, etc.)

mod audit;
pub mod auth;
mod console;
pub mod control;
mod federation;
pub mod grpc;
mod ivr;
mod ldap;
pub mod metrics;
mod mfa;
mod oidc;
mod provisioning;
pub mod rest;
mod saml;
pub mod telemetry;
mod tenants;
mod voicemail;
pub mod webhook;
pub mod ws;

pub use audit::AuditLog;
pub use auth::{ApiKeyConfig, AuthConfig, AuthError, AuthManager, Claims, Role, UserConfig};
pub use control::{CallController, ControlError, ControlResponse};
pub use grpc::{GrpcConfig, GrpcServer};
pub use ldap::{LdapAuthConfig, LdapConfigError, LdapUserConfig};
pub use metrics::{MetricsConfig, MetricsExporter};
pub use mfa::{MfaConfig, MfaConfigError, MfaUserConfig};
pub use oidc::{Oidc, OidcConfig, OidcConfigError, OidcUserConfig};
pub use provisioning::{
    Provisioning, ProvisioningConfig, ProvisioningDeviceConfig, ProvisioningError, Vendor,
};
pub use rest::{RestApi, RestConfig};
pub use saml::{Saml, SamlConfig, SamlConfigError, SamlUserConfig};
pub use telemetry::Telemetry;
pub use tenants::{
    prepaid_charge_micros, BilledDuration, MarginLine, MarginReport, MarginStatus, MarginTotals,
    PostpaidCredit, PostpaidError, PostpaidInvoice, PostpaidInvoiceItem, PostpaidPolicy,
    PostpaidTotals, PrepaidBalance, PrepaidError, PrepaidQuote, Tenancy, TenancyConfig,
    TenancyConfigError, TenantCdr, WholesaleCostBasis, WholesaleCostError,
};
pub use webhook::{
    sign_payload, verify_signature, WebhookConfig, WebhookDelivery, WebhookEndpoint, WebhookEvent,
    WebhookManager,
};
pub use ws::{WsConfig, WsEvent, WsServer};

use std::sync::Arc;

/// Main API server combining REST, WebSocket, and gRPC
pub struct ApiServer {
    rest: RestApi,
    ws: WsServer,
    grpc: GrpcServer,
    webhook: Arc<WebhookManager>,
    auth: Arc<AuthManager>,
    metrics: Arc<MetricsExporter>,
}

impl ApiServer {
    /// Create a new API server
    pub async fn new(
        rest_config: RestConfig,
        ws_config: WsConfig,
        grpc_config: GrpcConfig,
        webhook_config: WebhookConfig,
        auth_config: AuthConfig,
        metrics_config: MetricsConfig,
    ) -> Result<Self, ApiError> {
        let auth = Arc::new(AuthManager::new(auth_config));
        let metrics = Arc::new(MetricsExporter::new(metrics_config));
        let webhook = Arc::new(WebhookManager::new(webhook_config));

        let rest =
            RestApi::new(rest_config, auth.clone(), metrics.clone(), webhook.clone()).await?;
        let ws = WsServer::new(ws_config);
        let grpc = GrpcServer::new(grpc_config, auth.clone(), metrics.clone())
            .await
            .map_err(ApiError::Grpc)?;

        Ok(Self {
            rest,
            ws,
            grpc,
            webhook,
            auth,
            metrics,
        })
    }

    /// Start all servers
    pub async fn start(&self) -> Result<(), ApiError> {
        // Start REST API
        let rest_handle = self.rest.start().await?;

        // Start WebSocket server
        let ws_handle = self.ws.start();

        // Start gRPC server
        let grpc_handle = self.grpc.start();

        // Wait for all servers
        tokio::try_join!(
            async move { Ok::<_, ApiError>(rest_handle) },
            async move { Ok::<_, ApiError>(ws_handle) },
            async move { Ok::<_, ApiError>(grpc_handle) }
        )?;

        Ok(())
    }

    /// Stop all servers
    pub async fn stop(&self) -> Result<(), ApiError> {
        self.rest.stop().await?;
        self.ws.stop().await.map_err(ApiError::WebSocket)?;
        self.grpc.stop().await.map_err(ApiError::Grpc)?;
        Ok(())
    }

    pub fn rest(&self) -> &RestApi {
        &self.rest
    }

    pub fn ws(&self) -> &WsServer {
        &self.ws
    }

    pub fn grpc(&self) -> &GrpcServer {
        &self.grpc
    }

    pub fn webhook(&self) -> &WebhookManager {
        &self.webhook
    }

    pub fn auth(&self) -> &AuthManager {
        &self.auth
    }

    pub fn metrics(&self) -> &MetricsExporter {
        &self.metrics
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("REST API error: {0}")]
    Rest(String),
    #[error("WebSocket error: {0}")]
    WebSocket(String),
    #[error("gRPC error: {0}")]
    Grpc(String),
    #[error("Webhook error: {0}")]
    Webhook(String),
    #[error("Auth error: {0}")]
    Auth(String),
    #[error("Config error: {0}")]
    Config(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_api_server_creation() {
        // This would require full config setup
        // Just testing the types compile
    }
}
