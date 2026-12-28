//! Loads license configuration/trial state and verifies/activates offline signed tokens.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use pbx_license::{
    load_or_record_trial_start, load_token_file, parse_public_key_hex, read_trial_started_at,
    save_token_file, verify_token, LicenseClaims, LicenseError, LicenseManager, LicensePolicy,
};

use crate::config::LicenseConfig;

pub struct LoadedLicense {
    pub manager: Arc<LicenseManager>,
    pub trial_started_at: SystemTime,
    pub token_source: &'static str,
}

pub fn resolve_token(config: &LicenseConfig) -> Result<Option<String>, LicenseError> {
    if let Some(token) = config
        .token
        .as_deref()
        .map(str::trim)
        .filter(|token| !token.is_empty())
    {
        return Ok(Some(token.to_string()));
    }
    match config
        .file
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        Some(path) => load_token_file(Path::new(path)).map(Some),
        None => Ok(None),
    }
}

pub fn resolve_public_key(
    arg: Option<&str>,
    config: &LicenseConfig,
) -> Result<String, LicenseError> {
    if let Some(key) = arg.map(str::trim).filter(|key| !key.is_empty()) {
        return Ok(key.to_string());
    }
    config
        .public_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .ok_or_else(|| {
            LicenseError::InvalidPublicKey(
                "license public key is not configured (set [license] public_key or pass --public-key)"
                    .to_string(),
            )
        })
}

fn build_policy(config: &LicenseConfig, token: Option<String>) -> LicensePolicy {
    LicensePolicy {
        public_key: config.public_key.clone(),
        token,
        trial_days: config.trial_days,
        grace_days: config.grace_days,
        enforce: config.enforce,
    }
}

/// Build the runtime manager, recording the first trial start on disk when absent.
pub fn load(config: &LicenseConfig) -> Result<LoadedLicense, LicenseError> {
    let token = resolve_token(config)?;
    let token_source = match &token {
        None => "none",
        Some(_) => {
            let inline = config
                .token
                .as_deref()
                .is_some_and(|value| !value.trim().is_empty());
            if inline {
                "inline"
            } else {
                "file"
            }
        }
    };
    let now = SystemTime::now();
    let trial_started_at = load_or_record_trial_start(Path::new(&config.state_path), now)?;
    let manager = LicenseManager::new(build_policy(config, token))
        .with_trial_started_at(Some(trial_started_at));
    Ok(LoadedLicense {
        manager: Arc::new(manager),
        trial_started_at,
        token_source,
    })
}

/// Build the runtime manager without writing trial state (for read-only status checks).
pub fn evaluate_without_recording(
    config: &LicenseConfig,
    now: SystemTime,
) -> Result<LicenseManager, LicenseError> {
    let token = resolve_token(config)?;
    let trial_started_at = read_trial_started_at(Path::new(&config.state_path))?;
    Ok(LicenseManager::new(build_policy(config, token)).with_trial_started_at(trial_started_at))
}

pub fn verify_token_with_public_key(
    token: &str,
    public_key_hex: &str,
) -> Result<LicenseClaims, LicenseError> {
    let public_key = parse_public_key_hex(public_key_hex)?;
    verify_token(token, &public_key)
}

/// Verify an offline token file and install it at `destination`.
pub fn activate(
    token_file: &Path,
    public_key_hex: &str,
    destination: &Path,
) -> Result<LicenseClaims, LicenseError> {
    let token = load_token_file(token_file)?;
    let claims = verify_token_with_public_key(&token, public_key_hex)?;
    save_token_file(destination, &token)?;
    Ok(claims)
}

pub fn default_destination(config: &LicenseConfig, out: Option<&str>) -> Option<PathBuf> {
    if let Some(out) = out.map(str::trim).filter(|path| !path.is_empty()) {
        return Some(PathBuf::from(out));
    }
    config
        .file
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbx_license::LicenseKeypair;
    use std::time::Duration;
    use uuid::Uuid;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("rusterisk-license-{}", Uuid::new_v4()))
    }

    fn keypair() -> LicenseKeypair {
        LicenseKeypair::from_seed_hex(&"33".repeat(32)).expect("keypair")
    }

    #[test]
    fn load_records_trial_state_and_prefers_inline_token() {
        let dir = temp_dir();
        let state_path = dir.join("license-state.json");
        let file_token = dir.join("license.token");
        let keypair = keypair();
        let claims = LicenseClaims::new("lic-file", "Acme", 1_700_000_000, None);
        let file_signed = keypair.sign(&claims).expect("sign file token");
        save_token_file(&file_token, &file_signed).expect("write token file");

        let config = LicenseConfig {
            public_key: Some(keypair.public_key_hex()),
            file: Some(file_token.display().to_string()),
            state_path: state_path.display().to_string(),
            enforce: true,
            ..LicenseConfig::default()
        };
        let loaded = load(&config).expect("load from file");
        assert_eq!(loaded.token_source, "file");
        assert!(state_path.is_file(), "trial state recorded on first load");
        let evaluation = loaded.manager.evaluation(SystemTime::now());
        assert_eq!(evaluation.status, pbx_license::LicenseStatus::Licensed);
        assert_eq!(evaluation.customer.as_deref(), Some("Acme"));

        let loaded_again = load(&config).expect("load again");
        assert_eq!(loaded_again.trial_started_at, loaded.trial_started_at);

        let inline_claims = LicenseClaims::new("lic-inline", "Inline Co", 1_700_000_000, None);
        let inline_token = keypair.sign(&inline_claims).expect("sign inline token");
        let inline_config = LicenseConfig {
            token: Some(inline_token),
            ..config
        };
        let inline_loaded = load(&inline_config).expect("load inline");
        assert_eq!(inline_loaded.token_source, "inline");
        assert_eq!(
            inline_loaded
                .manager
                .evaluation(SystemTime::now())
                .license_id
                .as_deref(),
            Some("lic-inline")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evaluate_without_recording_uses_trial_window_when_unlicensed() {
        let dir = temp_dir();
        let state_path = dir.join("license-state.json");
        assert!(read_trial_started_at(&state_path)
            .expect("missing")
            .is_none());
        let config = LicenseConfig {
            trial_days: 10,
            grace_days: 2,
            state_path: state_path.display().to_string(),
            ..LicenseConfig::default()
        };
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        pbx_license::write_trial_started_at(&state_path, start).expect("write state");
        let manager = evaluate_without_recording(&config, start).expect("manager");
        let evaluation = manager.evaluation(start + Duration::from_secs(86_400));
        assert_eq!(evaluation.status, pbx_license::LicenseStatus::Trial);
        assert_eq!(evaluation.days_remaining, Some(9));

        let unlicensed_config = LicenseConfig {
            state_path: dir.join("missing.json").display().to_string(),
            ..config
        };
        let manager =
            evaluate_without_recording(&unlicensed_config, start).expect("no state manager");
        assert_eq!(
            manager.evaluation(start).status,
            pbx_license::LicenseStatus::Trial
        );
        assert!(
            !unlicensed_config.state_path.is_empty()
                && !Path::new(&unlicensed_config.state_path).exists(),
            "read-only evaluation must not create the trial state file"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn activate_verifies_signature_and_installs_token_file() {
        let dir = temp_dir();
        std::fs::create_dir_all(&dir).expect("temp dir");
        let keypair = keypair();
        let claims = LicenseClaims::new("lic-activate", "Acme", 1_700_000_000, None);
        let token = keypair.sign(&claims).expect("sign");
        let source = dir.join("incoming.token");
        let destination = dir.join("license.token");
        save_token_file(&source, &token).expect("write incoming");

        let verified =
            activate(&source, &keypair.public_key_hex(), &destination).expect("activate");
        assert_eq!(verified.license_id, "lic-activate");
        assert_eq!(
            load_token_file(&destination).expect("installed token"),
            token.trim()
        );

        let tampered_source = dir.join("tampered.token");
        save_token_file(&tampered_source, "RSK1.payload.forged").expect("write tampered");
        let tampered_destination = dir.join("should-not-exist.token");
        assert!(activate(
            &tampered_source,
            &keypair.public_key_hex(),
            &tampered_destination
        )
        .is_err());
        assert!(!tampered_destination.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn public_key_resolution_prefers_explicit_argument() {
        let config = LicenseConfig {
            public_key: Some("config-key".to_string()),
            ..LicenseConfig::default()
        };
        assert_eq!(
            resolve_public_key(Some("arg-key"), &config).expect("arg wins"),
            "arg-key"
        );
        assert_eq!(
            resolve_public_key(None, &config).expect("config fallback"),
            "config-key"
        );
        let empty = LicenseConfig::default();
        assert!(resolve_public_key(None, &empty).is_err());
    }
}
