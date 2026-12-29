use std::path::{Path, PathBuf};
use std::sync::Arc;

use pbx_acd::{FieldCipher, RouteStrategy};
use pbx_core::{Aor, Auth, Endpoint, Identify, Trunk};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub sip: SipConfig,
    #[serde(default)]
    pub media: MediaConfig,
    #[serde(default)]
    pub provisioning: Option<pbx_api::ProvisioningConfig>,
    #[serde(default)]
    pub security: SecurityConfig,
    #[serde(default)]
    pub webrtc: WebRtcConfig,
    #[serde(default)]
    pub turn: TurnConfig,
    #[serde(default)]
    pub dialplan: DialplanConfig,
    #[serde(default)]
    pub voicemail: VoicemailConfig,
    #[serde(default)]
    pub router: RouterConfig,
    #[serde(default)]
    pub ws: WsConfig,
    #[serde(default)]
    pub tenancy: Option<pbx_api::TenancyConfig>,
    #[serde(default, rename = "sip_lab_tenant")]
    pub sip_lab_tenants: Vec<crate::tenant_sip_lab::TenantConfig>,
    #[serde(default)]
    pub webhook: WebhookServerConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    #[serde(default)]
    pub logging: LoggingConfig,
    #[serde(default)]
    pub metrics: MetricsServerConfig,
    #[serde(default)]
    pub ai: AiConfig,
    #[serde(default)]
    pub capture: CaptureConfig,
    #[serde(default)]
    pub cluster: ClusterConfig,
    #[serde(default)]
    pub upgrade: UpgradeConfig,
    #[serde(default)]
    pub license: LicenseConfig,
    #[serde(default, rename = "auth")]
    pub auths: Vec<Auth>,
    #[serde(default, rename = "endpoint")]
    pub endpoints: Vec<Endpoint>,
    #[serde(default, rename = "aor")]
    pub aors: Vec<Aor>,
    #[serde(default, rename = "identify")]
    pub identifies: Vec<Identify>,
    #[serde(default, rename = "trunk")]
    pub trunks: Vec<Trunk>,
    #[serde(default, rename = "queue")]
    pub queues: Vec<QueueConfigEntry>,
    #[serde(default, rename = "agent")]
    pub agents: Vec<AgentConfigEntry>,
}

#[derive(Debug, Deserialize)]
pub struct QueueConfigEntry {
    pub name: String,
    #[serde(default)]
    pub strategy: RouteStrategy,
    #[serde(default = "default_queue_max_size")]
    pub max_size: usize,
    #[serde(default = "default_queue_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default)]
    pub music_on_hold: Option<String>,
    #[serde(default)]
    pub recording_enabled: bool,
    #[serde(default)]
    pub priority: i32,
}

fn default_queue_max_size() -> usize {
    50
}

fn default_queue_timeout_secs() -> u64 {
    300
}

#[derive(Debug, Deserialize)]
pub struct AgentConfigEntry {
    pub name: String,
    pub extension: String,
    #[serde(default)]
    pub queues: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default = "default_agent_max_concurrent_calls")]
    pub max_concurrent_calls: usize,
    #[serde(default = "default_agent_wrap_up_time_secs")]
    pub wrap_up_time_secs: u64,
}

fn default_agent_max_concurrent_calls() -> usize {
    1
}

fn default_agent_wrap_up_time_secs() -> u64 {
    30
}

#[derive(Debug, Clone, Deserialize)]
pub struct AiConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_ai_provider")]
    pub stt_provider: String,
    #[serde(default)]
    pub stt_api_key: Option<String>,
    #[serde(default)]
    pub stt_endpoint: Option<String>,
    #[serde(default)]
    pub stt_model: Option<String>,
    #[serde(default = "default_ai_provider")]
    pub tts_provider: String,
    #[serde(default)]
    pub tts_api_key: Option<String>,
    #[serde(default)]
    pub tts_endpoint: Option<String>,
    #[serde(default)]
    pub tts_voice: Option<String>,
    #[serde(default = "default_ai_language")]
    pub language: String,
    #[serde(default)]
    pub greeting: Option<String>,
    #[serde(default = "default_ai_listen")]
    pub listen: bool,
    #[serde(default = "default_ai_vad_enabled")]
    pub vad_enabled: bool,
}

fn default_ai_provider() -> String {
    "local".to_string()
}

fn default_ai_language() -> String {
    "en-US".to_string()
}

fn default_ai_listen() -> bool {
    true
}

fn default_ai_vad_enabled() -> bool {
    true
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            stt_provider: default_ai_provider(),
            stt_api_key: None,
            stt_endpoint: None,
            stt_model: None,
            tts_provider: default_ai_provider(),
            tts_api_key: None,
            tts_endpoint: None,
            tts_voice: None,
            language: default_ai_language(),
            greeting: None,
            listen: default_ai_listen(),
            vad_enabled: default_ai_vad_enabled(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ClusterConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_cluster_node_id")]
    pub node_id: String,
    #[serde(default = "default_cluster_address")]
    pub address: String,
    #[serde(default = "default_cluster_role")]
    pub role: String,
    #[serde(default = "default_cluster_heartbeat_secs")]
    pub heartbeat_secs: u64,
    #[serde(default = "default_cluster_node_timeout_secs")]
    pub node_timeout_secs: u64,
    #[serde(default = "default_cluster_lease_ttl_secs")]
    pub lease_ttl_secs: u64,
    #[serde(default = "default_cluster_cdr_single_writer")]
    pub cdr_single_writer: bool,
}

fn default_cluster_node_id() -> String {
    "node-1".to_string()
}

fn default_cluster_address() -> String {
    "127.0.0.1:5060".to_string()
}

fn default_cluster_role() -> String {
    "active".to_string()
}

fn default_cluster_heartbeat_secs() -> u64 {
    5
}

fn default_cluster_node_timeout_secs() -> u64 {
    15
}

fn default_cluster_lease_ttl_secs() -> u64 {
    10
}

fn default_cluster_cdr_single_writer() -> bool {
    true
}

impl Default for ClusterConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            node_id: default_cluster_node_id(),
            address: default_cluster_address(),
            role: default_cluster_role(),
            heartbeat_secs: default_cluster_heartbeat_secs(),
            node_timeout_secs: default_cluster_node_timeout_secs(),
            lease_ttl_secs: default_cluster_lease_ttl_secs(),
            cdr_single_writer: default_cluster_cdr_single_writer(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct UpgradeConfig {
    #[serde(default = "default_drain_timeout_secs")]
    pub drain_timeout_secs: u64,
}

fn default_drain_timeout_secs() -> u64 {
    60
}

impl Default for UpgradeConfig {
    fn default() -> Self {
        Self {
            drain_timeout_secs: default_drain_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct LicenseConfig {
    #[serde(default)]
    pub public_key: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default = "default_license_trial_days")]
    pub trial_days: u64,
    #[serde(default = "default_license_grace_days")]
    pub grace_days: u64,
    #[serde(default = "default_true")]
    pub enforce: bool,
    #[serde(default = "default_license_state_path")]
    pub state_path: String,
}

fn default_license_trial_days() -> u64 {
    30
}

fn default_license_grace_days() -> u64 {
    7
}

fn default_license_state_path() -> String {
    "license-state.json".to_string()
}

impl Default for LicenseConfig {
    fn default() -> Self {
        Self {
            public_key: None,
            token: None,
            file: None,
            trial_days: default_license_trial_days(),
            grace_days: default_license_grace_days(),
            enforce: true,
            state_path: default_license_state_path(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CaptureConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_capture_dir")]
    pub dir: String,
    #[serde(default = "default_capture_protocol")]
    pub include_sip: bool,
    #[serde(default = "default_capture_protocol")]
    pub include_rtp: bool,
}

fn default_capture_dir() -> String {
    "captures".to_string()
}

fn default_capture_protocol() -> bool {
    true
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: default_capture_dir(),
            include_sip: true,
            include_rtp: true,
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct SipConfig {
    pub bind: String,
    #[serde(default)]
    pub tcp_bind: Option<String>,
    #[serde(default)]
    pub tls_bind: Option<String>,
    #[serde(default)]
    pub ws_bind: Option<String>,
    #[serde(default)]
    pub wss_bind: Option<String>,
    #[serde(default)]
    pub tls_cert: Option<String>,
    #[serde(default)]
    pub tls_key: Option<String>,
    #[serde(default = "default_tls_reload_secs")]
    pub tls_reload_secs: u64,
}

fn default_tls_reload_secs() -> u64 {
    60
}

#[derive(Debug, Deserialize)]
pub struct SecurityConfig {
    #[serde(default)]
    pub acl: Vec<String>,
    #[serde(default)]
    pub rate_limit_burst: Option<u32>,
    #[serde(default)]
    pub rate_limit_refill_per_second: Option<f64>,
    #[serde(default)]
    pub fail2ban_max_failures: Option<u32>,
    #[serde(default = "default_fail2ban_window_secs")]
    pub fail2ban_window_secs: u64,
    #[serde(default = "default_fail2ban_ban_secs")]
    pub fail2ban_ban_secs: u64,
    #[serde(default)]
    pub field_encryption_key: Option<String>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            acl: Vec::new(),
            rate_limit_burst: None,
            rate_limit_refill_per_second: None,
            fail2ban_max_failures: None,
            fail2ban_window_secs: default_fail2ban_window_secs(),
            fail2ban_ban_secs: default_fail2ban_ban_secs(),
            field_encryption_key: None,
        }
    }
}

fn default_fail2ban_window_secs() -> u64 {
    300
}

fn default_fail2ban_ban_secs() -> u64 {
    600
}

#[derive(Debug, Deserialize)]
pub struct MediaConfig {
    #[serde(default = "default_media_bind")]
    pub bind: String,
    #[serde(default = "default_advertise_ip")]
    pub advertise_ip: String,
}

fn default_media_bind() -> String {
    "0.0.0.0".to_string()
}

fn default_advertise_ip() -> String {
    "127.0.0.1".to_string()
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            bind: default_media_bind(),
            advertise_ip: default_advertise_ip(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct WebRtcConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_webrtc_bind_ip")]
    pub bind_ip: String,
}

fn default_webrtc_bind_ip() -> String {
    "0.0.0.0".to_string()
}

impl Default for WebRtcConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_ip: default_webrtc_bind_ip(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct TurnConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_turn_bind_ip")]
    pub bind_ip: String,
    #[serde(default = "default_turn_port")]
    pub port: u16,
}

fn default_turn_bind_ip() -> String {
    "0.0.0.0".to_string()
}

fn default_turn_port() -> u16 {
    3478
}

impl Default for TurnConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_ip: default_turn_bind_ip(),
            port: default_turn_port(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct DialplanConfig {
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_dialplan_context")]
    pub default_context: String,
    #[serde(default)]
    pub sound_dir: Option<String>,
    #[serde(default)]
    pub recordings_dir: Option<String>,
    #[serde(default)]
    pub ivr_state_path: Option<String>,
}

fn default_dialplan_context() -> String {
    "default".to_string()
}

impl Default for DialplanConfig {
    fn default() -> Self {
        Self {
            path: None,
            default_context: default_dialplan_context(),
            sound_dir: None,
            recordings_dir: None,
            ivr_state_path: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct VoicemailConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_voicemail_dir")]
    pub dir: String,
    #[serde(default = "default_voicemail_max_message_secs")]
    pub max_message_secs: u64,
    #[serde(default = "default_voicemail_smtp_host")]
    pub smtp_host: String,
    #[serde(default = "default_voicemail_smtp_port")]
    pub smtp_port: u16,
    #[serde(default)]
    pub smtp_username: Option<String>,
    #[serde(default)]
    pub smtp_password: Option<String>,
    #[serde(default = "default_voicemail_smtp_from")]
    pub smtp_from: String,
    #[serde(default)]
    pub email_subject: Option<String>,
    #[serde(default)]
    pub email_body: Option<String>,
    #[serde(default)]
    pub branding: Option<pbx_voicemail::BrandingConfig>,
    #[serde(default, rename = "mailbox")]
    pub mailboxes: Vec<VoicemailMailboxConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VoicemailMailboxConfig {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
}

fn default_voicemail_dir() -> String {
    "voicemail".to_string()
}

fn default_voicemail_max_message_secs() -> u64 {
    180
}

fn default_voicemail_smtp_host() -> String {
    "127.0.0.1".to_string()
}

fn default_voicemail_smtp_port() -> u16 {
    25
}

fn default_voicemail_smtp_from() -> String {
    "voicemail@localhost".to_string()
}

impl Default for VoicemailConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dir: default_voicemail_dir(),
            max_message_secs: default_voicemail_max_message_secs(),
            smtp_host: default_voicemail_smtp_host(),
            smtp_port: default_voicemail_smtp_port(),
            smtp_username: None,
            smtp_password: None,
            smtp_from: default_voicemail_smtp_from(),
            email_subject: None,
            email_body: None,
            branding: None,
            mailboxes: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct RouterConfig {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_router_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_router_timeout_ms() -> u64 {
    2_000
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            url: None,
            timeout_ms: default_router_timeout_ms(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct WsConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_ws_bind_addr")]
    pub bind_addr: String,
    #[serde(default)]
    pub jwt_secret: Option<String>,
    #[serde(default = "default_ws_jwt_expiry_secs")]
    pub jwt_expiry_secs: u64,
    #[serde(default)]
    pub audit_log_path: Option<PathBuf>,
    #[serde(default)]
    pub ldap: Option<pbx_api::LdapAuthConfig>,
    #[serde(default)]
    pub mfa: Option<pbx_api::MfaConfig>,
    #[serde(default)]
    pub oidc: Option<pbx_api::OidcConfig>,
    #[serde(default)]
    pub saml: Option<pbx_api::SamlConfig>,
    #[serde(default, rename = "user")]
    pub users: Vec<WsUserConfig>,
}

#[derive(Debug, Deserialize)]
pub struct WsUserConfig {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_ws_user_role")]
    pub role: String,
}

fn default_ws_bind_addr() -> String {
    "0.0.0.0:8081".to_string()
}

fn default_ws_jwt_expiry_secs() -> u64 {
    3600
}

fn default_ws_user_role() -> String {
    "viewer".to_string()
}

impl Default for WsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: default_ws_bind_addr(),
            jwt_secret: None,
            jwt_expiry_secs: default_ws_jwt_expiry_secs(),
            audit_log_path: None,
            ldap: None,
            mfa: None,
            oidc: None,
            saml: None,
            users: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct WebhookServerConfig {
    #[serde(default = "default_webhook_retry_attempts")]
    pub retry_attempts: u32,
    #[serde(default = "default_webhook_timeout_secs")]
    pub timeout_secs: u64,
    #[serde(default = "default_webhook_retry_backoff_ms")]
    pub retry_backoff_ms: u64,
    #[serde(default = "default_webhook_cdr_batch_size")]
    pub cdr_batch_size: usize,
    #[serde(default = "default_webhook_cdr_batch_interval_secs")]
    pub cdr_batch_interval_secs: u64,
    #[serde(default, rename = "endpoint")]
    pub endpoints: Vec<WebhookEndpointConfig>,
}

fn default_webhook_retry_attempts() -> u32 {
    3
}

fn default_webhook_timeout_secs() -> u64 {
    5
}

fn default_webhook_retry_backoff_ms() -> u64 {
    250
}

fn default_webhook_cdr_batch_size() -> usize {
    10
}

fn default_webhook_cdr_batch_interval_secs() -> u64 {
    5
}

impl Default for WebhookServerConfig {
    fn default() -> Self {
        Self {
            retry_attempts: default_webhook_retry_attempts(),
            timeout_secs: default_webhook_timeout_secs(),
            retry_backoff_ms: default_webhook_retry_backoff_ms(),
            cdr_batch_size: default_webhook_cdr_batch_size(),
            cdr_batch_interval_secs: default_webhook_cdr_batch_interval_secs(),
            endpoints: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct WebhookEndpointConfig {
    pub id: String,
    pub url: String,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Default)]
pub struct StorageConfig {
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct LoggingConfig {
    #[serde(default = "default_log_format")]
    pub format: String,
    #[serde(default = "default_log_level")]
    pub level: String,
}

fn default_log_format() -> String {
    "text".to_string()
}

fn default_log_level() -> String {
    "info".to_string()
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            format: default_log_format(),
            level: default_log_level(),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct MetricsServerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub bind_addr: Option<String>,
    #[serde(default)]
    pub enable_otel: bool,
    #[serde(default)]
    pub otel_endpoint: Option<String>,
}

impl Default for MetricsServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: None,
            enable_otel: false,
            otel_endpoint: None,
        }
    }
}

impl Config {
    /// Load config from `RUSTERISK_CONFIG` (falling back to `./config.toml`),
    /// or return defaults when no file is present.
    pub fn load() -> anyhow::Result<Self> {
        let path = std::env::var("RUSTERISK_CONFIG").unwrap_or_else(|_| "config.toml".to_string());
        if Path::new(&path).exists() {
            return Self::load_from(Path::new(&path));
        }
        Ok(Config::default())
    }

    pub fn load_from(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|error| {
            anyhow::anyhow!("failed to read config {}: {error}", path.display())
        })?;
        Ok(toml::from_str(&text)?)
    }

    pub fn field_cipher(&self) -> anyhow::Result<Option<Arc<FieldCipher>>> {
        let secret = self
            .security
            .field_encryption_key
            .clone()
            .or_else(|| std::env::var("RUSTERISK_FIELD_ENCRYPTION_KEY").ok());
        match secret
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
        {
            Some(secret) => {
                let cipher = FieldCipher::from_secret(&secret)?;
                Ok(Some(Arc::new(cipher)))
            }
            None => Ok(None),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sip: SipConfig {
                bind: "0.0.0.0:5060".to_string(),
                tcp_bind: None,
                tls_bind: None,
                ws_bind: None,
                wss_bind: None,
                tls_cert: None,
                tls_key: None,
                tls_reload_secs: default_tls_reload_secs(),
            },
            media: MediaConfig {
                bind: default_media_bind(),
                advertise_ip: default_advertise_ip(),
            },
            provisioning: None,
            security: SecurityConfig::default(),
            webrtc: WebRtcConfig::default(),
            turn: TurnConfig::default(),
            dialplan: DialplanConfig::default(),
            voicemail: VoicemailConfig::default(),
            router: RouterConfig::default(),
            ws: WsConfig::default(),
            tenancy: None,
            sip_lab_tenants: Vec::new(),
            webhook: WebhookServerConfig::default(),
            storage: StorageConfig::default(),
            logging: LoggingConfig::default(),
            metrics: MetricsServerConfig::default(),
            ai: AiConfig::default(),
            capture: CaptureConfig::default(),
            cluster: ClusterConfig::default(),
            upgrade: UpgradeConfig::default(),
            license: LicenseConfig::default(),
            auths: Vec::new(),
            endpoints: Vec::new(),
            aors: Vec::new(),
            identifies: Vec::new(),
            trunks: Vec::new(),
            queues: Vec::new(),
            agents: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn upgrade_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[upgrade]
drain_timeout_secs = 45
"#,
        )
        .expect("upgrade config parses");
        assert_eq!(config.upgrade.drain_timeout_secs, 45);

        let default_config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"
"#,
        )
        .expect("default config parses");
        assert_eq!(default_config.upgrade.drain_timeout_secs, 60);
    }

    #[test]
    fn license_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[license]
public_key = "00ff"
token = "RSK1.payload.signature"
trial_days = 14
grace_days = 3
enforce = false
state_path = "state/license.json"
"#,
        )
        .expect("license config parses");
        assert_eq!(config.license.public_key.as_deref(), Some("00ff"));
        assert_eq!(
            config.license.token.as_deref(),
            Some("RSK1.payload.signature")
        );
        assert_eq!(config.license.trial_days, 14);
        assert_eq!(config.license.grace_days, 3);
        assert!(!config.license.enforce);
        assert_eq!(config.license.state_path, "state/license.json");

        let default_config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"
"#,
        )
        .expect("default config parses");
        assert_eq!(default_config.license.trial_days, 30);
        assert_eq!(default_config.license.grace_days, 7);
        assert!(default_config.license.enforce);
        assert_eq!(default_config.license.state_path, "license-state.json");
        assert!(default_config.license.public_key.is_none());
        assert!(default_config.license.token.is_none());
        assert!(default_config.license.file.is_none());
    }

    #[test]
    fn cluster_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[cluster]
enabled = true
node_id = "node-b"
address = "10.0.0.2:5060"
role = "standby"
heartbeat_secs = 2
node_timeout_secs = 8
lease_ttl_secs = 6
cdr_single_writer = false
"#,
        )
        .expect("cluster config parses");
        assert!(config.cluster.enabled);
        assert_eq!(config.cluster.node_id, "node-b");
        assert_eq!(config.cluster.address, "10.0.0.2:5060");
        assert_eq!(config.cluster.role, "standby");
        assert_eq!(config.cluster.heartbeat_secs, 2);
        assert_eq!(config.cluster.node_timeout_secs, 8);
        assert_eq!(config.cluster.lease_ttl_secs, 6);
        assert!(!config.cluster.cdr_single_writer);
    }

    #[test]
    fn capture_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[capture]
enabled = true
dir = "captures/calls"
include_sip = true
include_rtp = false
"#,
        )
        .expect("capture config parses");
        assert!(config.capture.enabled);
        assert_eq!(config.capture.dir, "captures/calls");
        assert!(config.capture.include_sip);
        assert!(!config.capture.include_rtp);
    }

    #[test]
    fn ai_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[ai]
enabled = true
stt_provider = "custom"
stt_api_key = "stt-key"
stt_endpoint = "ws://127.0.0.1:9001/stt"
stt_model = "whisper-large"
tts_provider = "piper"
tts_api_key = "tts-key"
tts_endpoint = "http://127.0.0.1:9002/tts"
tts_voice = "alloy"
language = "id-ID"
greeting = "Halo, ada yang bisa dibantu?"
listen = false
vad_enabled = false
"#,
        )
        .expect("ai config parses");
        assert!(config.ai.enabled);
        assert_eq!(config.ai.stt_provider, "custom");
        assert_eq!(config.ai.stt_api_key.as_deref(), Some("stt-key"));
        assert_eq!(config.ai.tts_provider, "piper");
        assert_eq!(config.ai.tts_voice.as_deref(), Some("alloy"));
        assert_eq!(config.ai.language, "id-ID");
        assert_eq!(
            config.ai.greeting.as_deref(),
            Some("Halo, ada yang bisa dibantu?")
        );
        assert!(!config.ai.listen);
        assert!(!config.ai.vad_enabled);
    }

    #[test]
    fn field_encryption_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[security]
field_encryption_key = "field-secret"
"#,
        )
        .expect("security config parses");
        assert_eq!(
            config.security.field_encryption_key.as_deref(),
            Some("field-secret")
        );
        assert!(config.field_cipher().expect("cipher builds").is_some());
    }

    #[test]
    fn voicemail_config_parses() {
        let config: Config = toml::from_str(
            r#"
[sip]
bind = "0.0.0.0:5060"

[voicemail]
enabled = true
dir = "vmdata"
max_message_secs = 90
smtp_host = "smtp.example.test"
smtp_port = 2525
smtp_username = "mailer"
smtp_password = "secret"
smtp_from = "vm@example.test"
email_subject = "VM {mailbox}"
email_body = "From {caller}"

[[voicemail.mailbox]]
id = "1000"
name = "Alice"
email = "alice@example.test"
"#,
        )
        .expect("voicemail config parses");
        assert!(config.voicemail.enabled);
        assert_eq!(config.voicemail.dir, "vmdata");
        assert_eq!(config.voicemail.max_message_secs, 90);
        assert_eq!(config.voicemail.smtp_host, "smtp.example.test");
        assert_eq!(config.voicemail.smtp_port, 2525);
        assert_eq!(config.voicemail.smtp_username.as_deref(), Some("mailer"));
        assert_eq!(config.voicemail.smtp_password.as_deref(), Some("secret"));
        assert_eq!(config.voicemail.smtp_from, "vm@example.test");
        assert_eq!(
            config.voicemail.email_subject.as_deref(),
            Some("VM {mailbox}")
        );
        assert_eq!(
            config.voicemail.email_body.as_deref(),
            Some("From {caller}")
        );
        assert_eq!(config.voicemail.mailboxes.len(), 1);
        assert_eq!(config.voicemail.mailboxes[0].id, "1000");
        assert_eq!(config.voicemail.mailboxes[0].name, "Alice");
        assert_eq!(
            config.voicemail.mailboxes[0].email.as_deref(),
            Some("alice@example.test")
        );
    }

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../config.toml.example");
        let config: Config = toml::from_str(text).expect("config.toml.example must parse");
        assert_eq!(config.sip.bind, "0.0.0.0:5060");
        assert!(config.sip.tcp_bind.is_none());
        assert!(config.sip.tls_bind.is_none());
        assert!(config.sip.ws_bind.is_none());
        assert!(config.sip.wss_bind.is_none());
        assert_eq!(config.sip.tls_reload_secs, 60);
        assert_eq!(config.media.bind, "0.0.0.0");
        assert_eq!(config.media.advertise_ip, "127.0.0.1");
        assert!(config.security.acl.is_empty());
        assert!(config.security.rate_limit_burst.is_none());
        assert!(config.security.fail2ban_max_failures.is_none());
        assert!(config.security.field_encryption_key.is_none());
        assert!(!config.webrtc.enabled);
        assert_eq!(config.webrtc.bind_ip, "0.0.0.0");
        assert!(!config.turn.enabled);
        assert_eq!(config.turn.port, 3478);
        assert!(config.dialplan.path.is_none());
        assert_eq!(config.dialplan.default_context, "default");
        assert!(config.dialplan.sound_dir.is_none());
        assert!(config.dialplan.recordings_dir.is_none());
        assert!(!config.voicemail.enabled);
        assert_eq!(config.voicemail.dir, "voicemail");
        assert_eq!(config.voicemail.max_message_secs, 180);
        assert_eq!(config.voicemail.smtp_host, "127.0.0.1");
        assert_eq!(config.voicemail.smtp_port, 25);
        assert!(config.voicemail.smtp_username.is_none());
        assert!(config.voicemail.smtp_password.is_none());
        assert_eq!(config.voicemail.smtp_from, "voicemail@localhost");
        assert!(config.voicemail.email_subject.is_none());
        assert!(config.voicemail.email_body.is_none());
        assert!(config.voicemail.mailboxes.is_empty());
        assert!(config.router.url.is_none());
        assert_eq!(config.router.timeout_ms, 2_000);
        assert!(!config.ws.enabled);
        assert_eq!(config.ws.bind_addr, "0.0.0.0:8081");
        assert!(config.ws.jwt_secret.is_none());
        assert_eq!(config.ws.jwt_expiry_secs, 3600);
        assert!(config.ws.users.is_empty());
        assert_eq!(config.webhook.retry_attempts, 3);
        assert_eq!(config.webhook.timeout_secs, 5);
        assert_eq!(config.webhook.retry_backoff_ms, 250);
        assert_eq!(config.webhook.cdr_batch_size, 10);
        assert_eq!(config.webhook.cdr_batch_interval_secs, 5);
        assert!(config.webhook.endpoints.is_empty());
        assert!(config.storage.url.is_none());
        assert_eq!(config.logging.format, "text");
        assert_eq!(config.logging.level, "info");
        assert!(!config.metrics.enabled);
        assert!(!config.ai.enabled);
        assert_eq!(config.ai.stt_provider, "local");
        assert_eq!(config.ai.tts_provider, "local");
        assert_eq!(config.ai.language, "en-US");
        assert!(config.ai.listen);
        assert!(config.ai.vad_enabled);
        assert!(config.ai.greeting.is_none());
        assert!(!config.capture.enabled);
        assert_eq!(config.capture.dir, "captures");
        assert!(config.capture.include_sip);
        assert!(config.capture.include_rtp);
        assert!(!config.cluster.enabled);
        assert_eq!(config.cluster.node_id, "node-1");
        assert_eq!(config.cluster.address, "127.0.0.1:5060");
        assert_eq!(config.cluster.role, "active");
        assert_eq!(config.cluster.heartbeat_secs, 5);
        assert_eq!(config.cluster.node_timeout_secs, 15);
        assert_eq!(config.cluster.lease_ttl_secs, 10);
        assert!(config.cluster.cdr_single_writer);
        assert_eq!(config.upgrade.drain_timeout_secs, 60);
        assert_eq!(config.license.trial_days, 30);
        assert_eq!(config.license.grace_days, 7);
        assert!(config.license.enforce);
        assert!(config.license.public_key.is_none());
        assert!(config.metrics.bind_addr.is_none());
        assert!(!config.metrics.enable_otel);
        assert!(config.metrics.otel_endpoint.is_none());
        assert!(config.auths.is_empty());
        assert!(config.endpoints.is_empty());
        assert!(config.aors.is_empty());
        assert!(config.identifies.is_empty());
        assert!(config.trunks.is_empty());
        assert!(config.queues.is_empty());
        assert!(config.agents.is_empty());
    }

    #[test]
    fn trunk_and_account_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [[auth]]
            id = "auth-trunk"
            username = "carrier"
            password = "secret"
            realm = "*"
            scheme = "sha-256"

            [[endpoint]]
            id = "ep-trunk"
            aors = ["trunk-aor"]
            auths = ["auth-trunk"]
            caller_id = "<sip:+15550000000@pbx.example>"
            codecs = ["ulaw", "opus"]

            [[aor]]
            id = "trunk-aor"
            endpoint = "ep-trunk"

            [[identify]]
            id = "id-carrier"
            endpoint = "ep-trunk"
            ip = "203.0.113.0/24"

            [[trunk]]
            id = "carrier"
            endpoint = "ep-trunk"
            direction = "both"
            targets = ["203.0.113.10:5060", "203.0.113.11:5060"]
            prefixes = ["1", "+62"]
            caller_id = "<sip:+15550000000@pbx.example>"
            max_cps = 5
            max_concurrent = 20
        "#;
        let config: Config = toml::from_str(text).expect("trunk config parses");
        assert_eq!(config.auths.len(), 1);
        assert_eq!(config.endpoints.len(), 1);
        assert_eq!(config.aors.len(), 1);
        assert_eq!(config.identifies.len(), 1);
        assert_eq!(config.trunks.len(), 1);
        assert_eq!(config.endpoints[0].codecs, vec!["ulaw", "opus"]);
        let trunk = &config.trunks[0];
        assert_eq!(trunk.id, "carrier");
        assert_eq!(trunk.targets.len(), 2);
        assert_eq!(trunk.prefixes, vec!["1", "+62"]);
        assert_eq!(trunk.max_cps, Some(5));
        assert_eq!(trunk.max_concurrent, Some(20));
    }

    #[test]
    fn security_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [security]
            acl = ["allow 10.0.0.0/8", "deny 192.0.2.0/24"]
            rate_limit_burst = 10
            rate_limit_refill_per_second = 2.5
            fail2ban_max_failures = 3
            fail2ban_window_secs = 60
            fail2ban_ban_secs = 120
        "#;
        let config: Config = toml::from_str(text).expect("security config parses");
        assert_eq!(config.security.acl.len(), 2);
        assert_eq!(config.security.rate_limit_burst, Some(10));
        assert_eq!(config.security.rate_limit_refill_per_second, Some(2.5));
        assert_eq!(config.security.fail2ban_max_failures, Some(3));
        assert_eq!(config.security.fail2ban_window_secs, 60);
        assert_eq!(config.security.fail2ban_ban_secs, 120);
    }

    #[test]
    fn tls_transport_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"
            tcp_bind = "0.0.0.0:5060"
            tls_bind = "0.0.0.0:5061"
            ws_bind = "0.0.0.0:8080"
            wss_bind = "0.0.0.0:8443"
            tls_cert = "/etc/letsencrypt/live/pbx.example/fullchain.pem"
            tls_key = "/etc/letsencrypt/live/pbx.example/privkey.pem"
            tls_reload_secs = 30
        "#;
        let config: Config = toml::from_str(text).expect("TLS transport config parses");
        assert_eq!(config.sip.tcp_bind.as_deref(), Some("0.0.0.0:5060"));
        assert_eq!(config.sip.tls_bind.as_deref(), Some("0.0.0.0:5061"));
        assert_eq!(config.sip.ws_bind.as_deref(), Some("0.0.0.0:8080"));
        assert_eq!(config.sip.wss_bind.as_deref(), Some("0.0.0.0:8443"));
        assert_eq!(
            config.sip.tls_cert.as_deref(),
            Some("/etc/letsencrypt/live/pbx.example/fullchain.pem")
        );
        assert_eq!(config.sip.tls_reload_secs, 30);
    }

    #[test]
    fn webrtc_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [webrtc]
            enabled = true
            bind_ip = "127.0.0.1"
        "#;
        let config: Config = toml::from_str(text).expect("webrtc config parses");
        assert!(config.webrtc.enabled);
        assert_eq!(config.webrtc.bind_ip, "127.0.0.1");
    }

    #[test]
    fn turn_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [turn]
            enabled = true
            bind_ip = "127.0.0.1"
            port = 3479
        "#;
        let config: Config = toml::from_str(text).expect("turn config parses");
        assert!(config.turn.enabled);
        assert_eq!(config.turn.bind_ip, "127.0.0.1");
        assert_eq!(config.turn.port, 3479);
    }

    #[test]
    fn dialplan_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [dialplan]
            path = "extensions.conf"
            default_context = "internal"
            sound_dir = "sounds"
            recordings_dir = "recordings"
        "#;
        let config: Config = toml::from_str(text).expect("dialplan config parses");
        assert_eq!(config.dialplan.path.as_deref(), Some("extensions.conf"));
        assert_eq!(config.dialplan.default_context, "internal");
        assert_eq!(config.dialplan.sound_dir.as_deref(), Some("sounds"));
        assert_eq!(
            config.dialplan.recordings_dir.as_deref(),
            Some("recordings")
        );
    }

    #[test]
    fn router_webhook_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [router]
            url = "http://127.0.0.1:9000/route"
            timeout_ms = 750
        "#;
        let config: Config = toml::from_str(text).expect("router config parses");
        assert_eq!(
            config.router.url.as_deref(),
            Some("http://127.0.0.1:9000/route")
        );
        assert_eq!(config.router.timeout_ms, 750);
    }

    #[test]
    fn acd_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [[queue]]
            name = "support"
            strategy = "round_robin"
            max_size = 20
            timeout_secs = 120
            music_on_hold = "default"
            recording_enabled = true
            priority = 5

            [[agent]]
            name = "Alice"
            extension = "1001"
            queues = ["support"]
            skills = ["support", "billing"]
            max_concurrent_calls = 2
            wrap_up_time_secs = 15
        "#;
        let config: Config = toml::from_str(text).expect("acd config parses");
        assert_eq!(config.queues.len(), 1);
        let queue = &config.queues[0];
        assert_eq!(queue.name, "support");
        assert_eq!(queue.strategy, pbx_acd::RouteStrategy::RoundRobin);
        assert_eq!(queue.max_size, 20);
        assert_eq!(queue.timeout_secs, 120);
        assert_eq!(queue.music_on_hold.as_deref(), Some("default"));
        assert!(queue.recording_enabled);
        assert_eq!(queue.priority, 5);
        assert_eq!(config.agents.len(), 1);
        let agent = &config.agents[0];
        assert_eq!(agent.name, "Alice");
        assert_eq!(agent.extension, "1001");
        assert_eq!(agent.queues, vec!["support"]);
        assert_eq!(agent.skills, vec!["support", "billing"]);
        assert_eq!(agent.max_concurrent_calls, 2);
        assert_eq!(agent.wrap_up_time_secs, 15);
    }

    #[test]
    fn webhook_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [webhook]
            retry_attempts = 4
            timeout_secs = 3
            retry_backoff_ms = 100
            cdr_batch_size = 25
            cdr_batch_interval_secs = 2

            [[webhook.endpoint]]
            id = "crm"
            url = "http://127.0.0.1:9000/events"
            events = ["call_started", "call_ended", "cdr_generated"]
            secret = "whsec-example"
            enabled = true

            [[webhook.endpoint]]
            id = "disabled"
            url = "http://127.0.0.1:9001/events"
            enabled = false
        "#;
        let config: Config = toml::from_str(text).expect("webhook config parses");
        assert_eq!(config.webhook.retry_attempts, 4);
        assert_eq!(config.webhook.timeout_secs, 3);
        assert_eq!(config.webhook.retry_backoff_ms, 100);
        assert_eq!(config.webhook.cdr_batch_size, 25);
        assert_eq!(config.webhook.cdr_batch_interval_secs, 2);
        assert_eq!(config.webhook.endpoints.len(), 2);
        let crm = &config.webhook.endpoints[0];
        assert_eq!(crm.id, "crm");
        assert_eq!(crm.url, "http://127.0.0.1:9000/events");
        assert_eq!(
            crm.events,
            vec!["call_started", "call_ended", "cdr_generated"]
        );
        assert_eq!(crm.secret.as_deref(), Some("whsec-example"));
        assert!(crm.enabled);
        let disabled = &config.webhook.endpoints[1];
        assert_eq!(disabled.id, "disabled");
        assert!(!disabled.enabled);
        assert!(disabled.events.is_empty());
        assert!(disabled.secret.is_none());
    }

    #[test]
    fn provisioning_config_is_opt_in_and_parses_phone_inventory() {
        assert!(Config::default().provisioning.is_none());
        let config: Config = toml::from_str(
            r#"
            [sip]
            bind = "0.0.0.0:5060"

            [provisioning]
            sip_host = "sip.example.test"
            sip_port = 5061
            transport = "tls"

            [[provisioning.device]]
            mac = "02:00:00:00:10:01"
            vendor = "cisco_mpp"
            endpoint = "phone-1001"
            token_env = "RUSTERISK_PROVISION_1001"
        "#,
        )
        .unwrap();
        let provisioning = config.provisioning.unwrap();
        assert_eq!(
            provisioning.transport,
            Some(pbx_core::model::Transport::Tls)
        );
        assert!(matches!(
            provisioning.devices[0].vendor,
            pbx_api::Vendor::CiscoMpp
        ));
    }

    #[test]
    fn ws_console_rbac_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [ws]
            enabled = true
            bind_addr = "127.0.0.1:8081"
            jwt_secret = "console-secret"
            jwt_expiry_secs = 1800

            [[ws.user]]
            username = "admin"
            password = "admin-pass"
            name = "Administrator"
            role = "admin"

            [[ws.user]]
            username = "viewer"
            password = "view-pass"
        "#;
        let config: Config = toml::from_str(text).expect("ws console config parses");
        assert!(config.ws.enabled);
        assert_eq!(config.ws.jwt_secret.as_deref(), Some("console-secret"));
        assert_eq!(config.ws.jwt_expiry_secs, 1800);
        assert_eq!(config.ws.users.len(), 2);
        assert_eq!(config.ws.users[0].username, "admin");
        assert_eq!(config.ws.users[0].role, "admin");
        assert_eq!(config.ws.users[0].name, "Administrator");
        assert_eq!(config.ws.users[1].username, "viewer");
        assert_eq!(config.ws.users[1].role, "viewer");
    }

    #[test]
    fn ws_ldap_config_parses_without_local_users() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [ws]
            enabled = true
            jwt_secret = "test-only"

            [ws.ldap]
            url = "ldaps://directory.example.org:636"

            [[ws.ldap.user]]
            username = "ops"
            bind_dn = "uid=ops,dc=example,dc=org"
            role = "supervisor"
        "#;
        let config: Config = toml::from_str(text).expect("LDAP-only console config parses");
        assert!(config.ws.users.is_empty());
        let ldap = config.ws.ldap.expect("LDAP section");
        assert_eq!(ldap.url, "ldaps://directory.example.org:636");
        assert_eq!(ldap.users[0].role, pbx_api::Role::Supervisor);
        assert!(pbx_api::AuthManager::new(pbx_api::AuthConfig::default())
            .with_ldap(ldap)
            .is_ok());
    }

    #[test]
    fn logging_and_metrics_config_parse() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [logging]
            format = "json"
            level = "debug"

            [metrics]
            enabled = true
            bind_addr = "127.0.0.1:9090"
            enable_otel = true
            otel_endpoint = "http://127.0.0.1:4317"
        "#;
        let config: Config = toml::from_str(text).expect("observability config parses");
        assert_eq!(config.logging.format, "json");
        assert_eq!(config.logging.level, "debug");
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.bind_addr.as_deref(), Some("127.0.0.1:9090"));
        assert!(config.metrics.enable_otel);
        assert_eq!(
            config.metrics.otel_endpoint.as_deref(),
            Some("http://127.0.0.1:4317")
        );
    }

    #[test]
    fn storage_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [storage]
            url = "sqlite://rusterisk.db"
        "#;
        let config: Config = toml::from_str(text).expect("storage config parses");
        assert_eq!(config.storage.url.as_deref(), Some("sqlite://rusterisk.db"));

        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [storage]
            url = "postgres://rusterisk:secret@localhost/rusterisk"
        "#;
        let config: Config = toml::from_str(text).expect("postgres storage config parses");
        assert_eq!(
            config.storage.url.as_deref(),
            Some("postgres://rusterisk:secret@localhost/rusterisk")
        );
    }

    #[test]
    fn ws_control_config_parses() {
        let text = r#"
            [sip]
            bind = "0.0.0.0:5060"

            [ws]
            enabled = true
            bind_addr = "127.0.0.1:8081"
        "#;
        let config: Config = toml::from_str(text).expect("ws config parses");
        assert!(config.ws.enabled);
        assert_eq!(config.ws.bind_addr, "127.0.0.1:8081");
    }
}
