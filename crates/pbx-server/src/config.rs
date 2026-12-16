use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub sip: SipConfig,
    #[serde(default)]
    pub media: MediaConfig,
    #[serde(default)]
    pub security: SecurityConfig,
}

#[derive(Debug, Deserialize)]
pub struct SipConfig {
    pub bind: String,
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

impl Config {
    /// Load config from `RUSTERISK_CONFIG` (falling back to `./config.toml`),
    /// or return defaults when no file is present.
    pub fn load() -> anyhow::Result<Self> {
        let path = std::env::var("RUSTERISK_CONFIG").unwrap_or_else(|_| "config.toml".to_string());
        if Path::new(&path).exists() {
            let text = std::fs::read_to_string(&path)?;
            return Ok(toml::from_str(&text)?);
        }
        Ok(Config::default())
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sip: SipConfig {
                bind: "0.0.0.0:5060".to_string(),
            },
            media: MediaConfig {
                bind: default_media_bind(),
                advertise_ip: default_advertise_ip(),
            },
            security: SecurityConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Config;

    #[test]
    fn example_config_parses() {
        let text = include_str!("../../../config.toml.example");
        let config: Config = toml::from_str(text).expect("config.toml.example must parse");
        assert_eq!(config.sip.bind, "0.0.0.0:5060");
        assert_eq!(config.media.bind, "0.0.0.0");
        assert_eq!(config.media.advertise_ip, "127.0.0.1");
        assert!(config.security.acl.is_empty());
        assert!(config.security.rate_limit_burst.is_none());
        assert!(config.security.fail2ban_max_failures.is_none());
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
}
