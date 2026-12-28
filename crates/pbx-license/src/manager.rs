//! Trial/grace/expiry evaluation for offline licenses and trial state persistence.

use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::claims::{LicenseClaims, LicenseLimits};
use crate::crypto::{parse_public_key_hex, verify_token, LicenseError};

pub const SECONDS_PER_DAY: i64 = 86_400;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicensePolicy {
    #[serde(default)]
    pub public_key: Option<String>,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default = "default_trial_days")]
    pub trial_days: u64,
    #[serde(default = "default_grace_days")]
    pub grace_days: u64,
    #[serde(default = "default_enforce")]
    pub enforce: bool,
}

fn default_trial_days() -> u64 {
    30
}

fn default_grace_days() -> u64 {
    7
}

fn default_enforce() -> bool {
    true
}

impl Default for LicensePolicy {
    fn default() -> Self {
        Self {
            public_key: None,
            token: None,
            trial_days: default_trial_days(),
            grace_days: default_grace_days(),
            enforce: default_enforce(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LicenseStatus {
    Licensed,
    Trial,
    Grace,
    Expired,
    Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LicenseEvaluation {
    pub status: LicenseStatus,
    pub edition: String,
    pub customer: Option<String>,
    pub license_id: Option<String>,
    pub features: Vec<String>,
    pub limits: LicenseLimits,
    pub issued_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub grace_ends_at: Option<i64>,
    pub days_remaining: Option<i64>,
    pub enforce: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LicenseBlock {
    Expired(String),
    LimitExceeded { limit: u32, active: usize },
}

impl fmt::Display for LicenseBlock {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LicenseBlock::Expired(reason) => write!(formatter, "{reason}"),
            LicenseBlock::LimitExceeded { limit, active } => write!(
                formatter,
                "concurrent call limit reached ({active} active, license limit {limit})"
            ),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LicenseManager {
    policy: LicensePolicy,
    trial_started_at: Option<SystemTime>,
}

impl LicenseManager {
    pub fn new(policy: LicensePolicy) -> Self {
        Self {
            policy,
            trial_started_at: None,
        }
    }

    pub fn with_trial_started_at(mut self, started_at: Option<SystemTime>) -> Self {
        self.trial_started_at = started_at;
        self
    }

    pub fn policy(&self) -> &LicensePolicy {
        &self.policy
    }

    pub fn enforce(&self) -> bool {
        self.policy.enforce
    }

    pub fn evaluation(&self, now: SystemTime) -> LicenseEvaluation {
        let now_secs = unix_secs(now);
        if let Some(token) = self
            .policy
            .token
            .as_deref()
            .map(str::trim)
            .filter(|token| !token.is_empty())
        {
            return match self.verify(token) {
                Ok(claims) => self.evaluate_license(claims, now_secs),
                Err(error) => LicenseEvaluation {
                    status: LicenseStatus::Invalid,
                    edition: "invalid".to_string(),
                    customer: None,
                    license_id: None,
                    features: Vec::new(),
                    limits: LicenseLimits::default(),
                    issued_at: None,
                    expires_at: None,
                    grace_ends_at: None,
                    days_remaining: Some(0),
                    enforce: self.policy.enforce,
                    message: Some(format!("invalid license: {error}")),
                },
            };
        }
        self.evaluate_trial(now_secs)
    }

    fn verify(&self, token: &str) -> Result<LicenseClaims, LicenseError> {
        let key_hex = self.policy.public_key.as_deref().ok_or_else(|| {
            LicenseError::InvalidPublicKey("license public_key is not configured".to_string())
        })?;
        let key = parse_public_key_hex(key_hex)?;
        verify_token(token, &key)
    }

    fn evaluate_license(&self, claims: LicenseClaims, now_secs: i64) -> LicenseEvaluation {
        let base = LicenseEvaluation {
            status: LicenseStatus::Licensed,
            edition: claims.edition.clone(),
            customer: Some(claims.customer.clone()),
            license_id: Some(claims.license_id.clone()),
            features: claims.features.clone(),
            limits: claims.limits.clone(),
            issued_at: Some(claims.issued_at),
            expires_at: claims.expires_at,
            grace_ends_at: None,
            days_remaining: None,
            enforce: self.policy.enforce,
            message: None,
        };
        if let Some(not_before) = claims.not_before {
            if now_secs < not_before {
                return LicenseEvaluation {
                    status: LicenseStatus::Invalid,
                    days_remaining: Some(0),
                    message: Some(format!("license is not valid before {not_before}")),
                    ..base
                };
            }
        }
        let Some(expires_at) = claims.expires_at else {
            return base;
        };
        if now_secs < expires_at {
            return LicenseEvaluation {
                days_remaining: Some(days_remaining(expires_at - now_secs)),
                ..base
            };
        }
        let grace_end = expires_at + self.policy.grace_days as i64 * SECONDS_PER_DAY;
        if now_secs < grace_end {
            return LicenseEvaluation {
                status: LicenseStatus::Grace,
                grace_ends_at: Some(grace_end),
                days_remaining: Some(days_remaining(grace_end - now_secs)),
                message: Some("license expired; running in grace period".to_string()),
                ..base
            };
        }
        LicenseEvaluation {
            status: LicenseStatus::Expired,
            grace_ends_at: Some(grace_end),
            days_remaining: Some(0),
            message: Some("license expired past grace period".to_string()),
            ..base
        }
    }

    fn evaluate_trial(&self, now_secs: i64) -> LicenseEvaluation {
        let trial_started = self.trial_started_at.map(unix_secs).unwrap_or(now_secs);
        let base = LicenseEvaluation {
            status: LicenseStatus::Expired,
            edition: "trial".to_string(),
            customer: None,
            license_id: None,
            features: Vec::new(),
            limits: LicenseLimits::default(),
            issued_at: None,
            expires_at: None,
            grace_ends_at: None,
            days_remaining: Some(0),
            enforce: self.policy.enforce,
            message: None,
        };
        if self.policy.trial_days == 0 {
            return LicenseEvaluation {
                message: Some("no license installed and trial is disabled".to_string()),
                ..base
            };
        }
        let trial_end = trial_started + self.policy.trial_days as i64 * SECONDS_PER_DAY;
        if now_secs < trial_end {
            return LicenseEvaluation {
                status: LicenseStatus::Trial,
                expires_at: Some(trial_end),
                days_remaining: Some(days_remaining(trial_end - now_secs)),
                message: Some("trial active; no license installed".to_string()),
                ..base
            };
        }
        let grace_end = trial_end + self.policy.grace_days as i64 * SECONDS_PER_DAY;
        if now_secs < grace_end {
            return LicenseEvaluation {
                status: LicenseStatus::Grace,
                expires_at: Some(trial_end),
                grace_ends_at: Some(grace_end),
                days_remaining: Some(days_remaining(grace_end - now_secs)),
                message: Some("trial expired; running in grace period".to_string()),
                ..base
            };
        }
        LicenseEvaluation {
            expires_at: Some(trial_end),
            grace_ends_at: Some(grace_end),
            message: Some("trial expired past grace period; install a license".to_string()),
            ..base
        }
    }

    /// Check whether a new call may start. Expired/invalid licenses and
    /// exhausted concurrent-call limits are enforced only when `enforce` is on.
    pub fn check_new_call(
        &self,
        now: SystemTime,
        active_calls: usize,
    ) -> Result<LicenseEvaluation, LicenseBlock> {
        let evaluation = self.evaluation(now);
        if self.policy.enforce {
            match evaluation.status {
                LicenseStatus::Expired | LicenseStatus::Invalid => {
                    let reason = evaluation
                        .message
                        .clone()
                        .unwrap_or_else(|| "license is not valid".to_string());
                    return Err(LicenseBlock::Expired(reason));
                }
                LicenseStatus::Licensed | LicenseStatus::Trial | LicenseStatus::Grace => {}
            }
            if let Some(limit) = evaluation.limits.max_concurrent_calls {
                if active_calls >= limit as usize {
                    return Err(LicenseBlock::LimitExceeded {
                        limit,
                        active: active_calls,
                    });
                }
            }
        }
        Ok(evaluation)
    }

    pub fn has_feature(&self, now: SystemTime, feature: &str) -> bool {
        let evaluation = self.evaluation(now);
        if matches!(
            evaluation.status,
            LicenseStatus::Expired | LicenseStatus::Invalid
        ) {
            return false;
        }
        evaluation
            .features
            .iter()
            .any(|item| item.eq_ignore_ascii_case(feature))
    }
}

fn unix_secs(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

fn system_time_from_secs(secs: i64) -> SystemTime {
    if secs <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    }
}

fn days_remaining(seconds: i64) -> i64 {
    if seconds <= 0 {
        0
    } else {
        (seconds + SECONDS_PER_DAY - 1) / SECONDS_PER_DAY
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct LicenseStateFile {
    #[serde(default)]
    trial_started_at: Option<i64>,
}

pub fn read_trial_started_at(path: &Path) -> Result<Option<SystemTime>, LicenseError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let state: LicenseStateFile = serde_json::from_str(&text)
                .map_err(|error| LicenseError::Io(format!("{}: {error}", path.display())))?;
            Ok(state.trial_started_at.map(system_time_from_secs))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(LicenseError::Io(format!("{}: {error}", path.display()))),
    }
}

pub fn write_trial_started_at(path: &Path, started_at: SystemTime) -> Result<(), LicenseError> {
    let state = LicenseStateFile {
        trial_started_at: Some(unix_secs(started_at)),
    };
    let text = serde_json::to_string_pretty(&state)
        .map_err(|error| LicenseError::Io(error.to_string()))?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| LicenseError::Io(format!("{}: {error}", parent.display())))?;
        }
    }
    std::fs::write(path, text)
        .map_err(|error| LicenseError::Io(format!("{}: {error}", path.display())))
}

/// Read the persisted trial start time, recording `now` on first run.
pub fn load_or_record_trial_start(
    path: &Path,
    now: SystemTime,
) -> Result<SystemTime, LicenseError> {
    if let Some(started_at) = read_trial_started_at(path)? {
        return Ok(started_at);
    }
    let started_at = system_time_from_secs(unix_secs(now));
    write_trial_started_at(path, started_at)?;
    Ok(started_at)
}

pub fn load_token_file(path: &Path) -> Result<String, LicenseError> {
    std::fs::read_to_string(path)
        .map(|text| text.trim().to_string())
        .map_err(|error| {
            LicenseError::Io(format!(
                "failed to read license file {}: {error}",
                path.display()
            ))
        })
}

pub fn save_token_file(path: &Path, token: &str) -> Result<(), LicenseError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|error| LicenseError::Io(format!("{}: {error}", parent.display())))?;
        }
    }
    std::fs::write(path, format!("{}\n", token.trim()))
        .map_err(|error| LicenseError::Io(format!("{}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::LicenseKeypair;
    use uuid::Uuid;

    fn seed_keypair() -> LicenseKeypair {
        LicenseKeypair::from_seed_hex(&"22".repeat(32)).expect("keypair")
    }

    fn signed_manager(expires_at: i64, grace_days: u64) -> (LicenseManager, LicenseKeypair) {
        let keypair = seed_keypair();
        let mut claims = LicenseClaims::new("lic-9", "Acme", 1_700_000_000, Some(expires_at));
        claims.edition = "pro".to_string();
        claims.features = vec!["ai".to_string()];
        claims.limits.max_concurrent_calls = Some(2);
        let token = keypair.sign(&claims).expect("sign");
        let manager = LicenseManager::new(LicensePolicy {
            public_key: Some(keypair.public_key_hex()),
            token: Some(token),
            trial_days: 30,
            grace_days,
            enforce: true,
        });
        (manager, keypair)
    }

    fn at(secs: i64) -> SystemTime {
        system_time_from_secs(secs)
    }

    #[test]
    fn trial_moves_from_trial_to_grace_to_expired() {
        let start = 1_700_000_000;
        let manager = LicenseManager::new(LicensePolicy {
            trial_days: 10,
            grace_days: 3,
            ..LicensePolicy::default()
        })
        .with_trial_started_at(Some(at(start)));

        let trial = manager.evaluation(at(start + 9 * SECONDS_PER_DAY));
        assert_eq!(trial.status, LicenseStatus::Trial);
        assert_eq!(trial.edition, "trial");
        assert_eq!(trial.days_remaining, Some(1));

        let grace = manager.evaluation(at(start + 10 * SECONDS_PER_DAY));
        assert_eq!(grace.status, LicenseStatus::Grace);
        assert_eq!(grace.grace_ends_at, Some(start + 13 * SECONDS_PER_DAY));
        assert_eq!(grace.days_remaining, Some(3));

        let expired = manager.evaluation(at(start + 13 * SECONDS_PER_DAY));
        assert_eq!(expired.status, LicenseStatus::Expired);
        assert_eq!(expired.days_remaining, Some(0));
    }

    #[test]
    fn license_goes_through_valid_grace_and_expired() {
        let expires_at = 1_800_000_000;
        let (manager, _) = signed_manager(expires_at, 5);

        let valid = manager.evaluation(at(expires_at - 100));
        assert_eq!(valid.status, LicenseStatus::Licensed);
        assert_eq!(valid.edition, "pro");
        assert_eq!(valid.customer.as_deref(), Some("Acme"));
        assert_eq!(valid.limits.max_concurrent_calls, Some(2));
        assert!(valid.features.contains(&"ai".to_string()));

        let grace = manager.evaluation(at(expires_at + 2 * SECONDS_PER_DAY));
        assert_eq!(grace.status, LicenseStatus::Grace);
        assert_eq!(grace.days_remaining, Some(3));

        let expired = manager.evaluation(at(expires_at + 5 * SECONDS_PER_DAY));
        assert_eq!(expired.status, LicenseStatus::Expired);
    }

    #[test]
    fn perpetual_and_not_yet_valid_licenses() {
        let keypair = seed_keypair();
        let mut claims = LicenseClaims::new("lic-perp", "Acme", 1_700_000_000, None);
        claims.not_before = Some(1_700_000_000 + 100);
        let token = keypair.sign(&claims).expect("sign");
        let manager = LicenseManager::new(LicensePolicy {
            public_key: Some(keypair.public_key_hex()),
            token: Some(token),
            ..LicensePolicy::default()
        });
        assert_eq!(
            manager.evaluation(at(1_700_000_050)).status,
            LicenseStatus::Invalid
        );
        let valid = manager.evaluation(at(1_700_000_100));
        assert_eq!(valid.status, LicenseStatus::Licensed);
        assert_eq!(valid.expires_at, None);
        assert_eq!(valid.days_remaining, None);
        assert_eq!(
            manager.evaluation(at(2_000_000_000)).status,
            LicenseStatus::Licensed
        );
    }

    #[test]
    fn invalid_token_or_missing_public_key_is_invalid() {
        let keypair = seed_keypair();
        let token = keypair
            .sign(&LicenseClaims::new("lic-bad", "Acme", 1_700_000_000, None))
            .expect("sign");
        let wrong_key = LicenseKeypair::generate().expect("other keypair");
        let manager = LicenseManager::new(LicensePolicy {
            public_key: Some(wrong_key.public_key_hex()),
            token: Some(token),
            ..LicensePolicy::default()
        });
        let evaluation = manager.evaluation(at(1_700_000_000));
        assert_eq!(evaluation.status, LicenseStatus::Invalid);
        assert!(evaluation
            .message
            .as_deref()
            .unwrap_or("")
            .contains("invalid license"));

        let no_key = LicenseManager::new(LicensePolicy {
            public_key: None,
            token: Some("RSK1.a.b".to_string()),
            ..Default::default()
        });
        assert_eq!(
            no_key.evaluation(at(1_700_000_000)).status,
            LicenseStatus::Invalid
        );
    }

    #[test]
    fn trial_disabled_without_license_is_expired() {
        let manager = LicenseManager::new(LicensePolicy {
            trial_days: 0,
            ..LicensePolicy::default()
        });
        let evaluation = manager.evaluation(at(1_700_000_000));
        assert_eq!(evaluation.status, LicenseStatus::Expired);
        assert_eq!(evaluation.edition, "trial");
    }

    #[test]
    fn check_new_call_enforces_expiry_and_limits_only_when_enabled() {
        let expires_at = 1_800_000_000;
        let (manager, _) = signed_manager(expires_at, 5);
        assert!(manager.check_new_call(at(expires_at - 10), 1).is_ok());
        assert_eq!(
            manager.check_new_call(at(expires_at - 10), 2),
            Err(LicenseBlock::LimitExceeded {
                limit: 2,
                active: 2
            })
        );
        assert!(matches!(
            manager.check_new_call(at(expires_at + 10 * SECONDS_PER_DAY), 0),
            Err(LicenseBlock::Expired(_))
        ));
        assert!(manager.has_feature(at(expires_at - 10), "AI"));
        assert!(!manager.has_feature(at(expires_at + 10 * SECONDS_PER_DAY), "ai"));

        let relaxed = LicenseManager::new(LicensePolicy {
            public_key: manager.policy().public_key.clone(),
            token: manager.policy().token.clone(),
            trial_days: 30,
            grace_days: 5,
            enforce: false,
        });
        assert!(relaxed
            .check_new_call(at(expires_at + 10 * SECONDS_PER_DAY), 99)
            .is_ok());
    }

    #[test]
    fn trial_state_file_records_start_once_and_roundtrips() {
        let dir = std::env::temp_dir().join(format!("rusterisk-license-{}", Uuid::new_v4()));
        let path = dir.join("license-state.json");
        let first = load_or_record_trial_start(&path, at(1_700_000_000)).expect("first");
        assert_eq!(first, at(1_700_000_000));
        let second = load_or_record_trial_start(&path, at(1_700_000_999)).expect("second");
        assert_eq!(second, first, "existing trial start is kept");
        assert_eq!(read_trial_started_at(&path).expect("read"), Some(first));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_file_roundtrip_trims_whitespace() {
        let dir = std::env::temp_dir().join(format!("rusterisk-license-{}", Uuid::new_v4()));
        let path = dir.join("license.token");
        save_token_file(&path, "  RSK1.payload.signature  ").expect("save");
        assert_eq!(
            load_token_file(&path).expect("load"),
            "RSK1.payload.signature"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
