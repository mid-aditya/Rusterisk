use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Config {
    pub sip: SipConfig,
    #[serde(default)]
    pub media: MediaConfig,
}

#[derive(Debug, Deserialize)]
pub struct SipConfig {
    pub bind: String,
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
    }
}
