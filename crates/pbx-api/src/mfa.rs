use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use sqlx::SqlitePool;
use totp_rs::{Algorithm, Secret, TOTP};

const STEP_SECONDS: u64 = 30;
const ATTEMPT_WINDOW_SECONDS: u64 = 60;
const ATTEMPTS_PER_WINDOW: i64 = 5;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MfaConfig {
    pub state_path: PathBuf,
    #[serde(rename = "user")]
    pub users: Vec<MfaUserConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MfaUserConfig {
    pub username: String,
    pub secret_env: String,
}

#[derive(Debug, thiserror::Error)]
pub enum MfaConfigError {
    #[error("MFA requires at least one user and a persistent SQLite state path")]
    MissingConfig,
    #[error("MFA user '{0}' is not a configured local or LDAP account")]
    UnknownUser(String),
    #[error("duplicate MFA user or secret for '{0}'")]
    Duplicate(String),
    #[error(
        "missing or invalid MFA secret for '{0}' (expected a Base32 secret of at least 20 bytes)"
    )]
    Secret(String),
    #[error("cannot prepare MFA state file: {0}")]
    File(#[from] std::io::Error),
    #[error("cannot open MFA state database: {0}")]
    Storage(#[from] sqlx::Error),
}

pub(crate) struct Mfa {
    secrets: HashMap<String, TOTP>,
    pool: SqlitePool,
}

impl Mfa {
    pub(crate) async fn open(
        config: MfaConfig,
        has_user: impl Fn(&str) -> bool,
    ) -> Result<Self, MfaConfigError> {
        let mut secrets: HashMap<String, TOTP> = HashMap::new();
        let mut env_names = HashSet::new();
        if config.users.is_empty()
            || config.state_path.as_os_str().is_empty()
            || config.state_path == Path::new(":memory:")
        {
            return Err(MfaConfigError::MissingConfig);
        }
        for user in config.users {
            if !has_user(&user.username) {
                return Err(MfaConfigError::UnknownUser(user.username));
            }
            if secrets.contains_key(&user.username) || !env_names.insert(user.secret_env.clone()) {
                return Err(MfaConfigError::Duplicate(user.username));
            }
            let invalid = || MfaConfigError::Secret(user.username.clone());
            let value = std::env::var(user.secret_env).map_err(|_| invalid())?;
            let secret = Secret::Encoded(value).to_bytes().map_err(|_| invalid())?;
            if secret.len() < 20 {
                return Err(invalid());
            }
            if secrets.values().any(|existing| existing.secret == secret) {
                return Err(MfaConfigError::Duplicate(user.username));
            }
            let totp =
                TOTP::new(Algorithm::SHA1, 6, 0, STEP_SECONDS, secret).map_err(|_| invalid())?;
            secrets.insert(user.username, totp);
        }
        Ok(Self {
            secrets,
            pool: open_state(&config.state_path).await?,
        })
    }

    pub(crate) async fn verify(
        &self,
        username: &str,
        code: Option<&str>,
        now: u64,
    ) -> Result<bool, sqlx::Error> {
        let Some(totp) = self.secrets.get(username) else {
            return Ok(true);
        };
        let Some(code) =
            code.filter(|code| code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()))
        else {
            return Ok(false);
        };
        if now == 0 {
            return Ok(false);
        }
        let window = (now / ATTEMPT_WINDOW_SECONDS) as i64;
        let attempt = sqlx::query(
            "INSERT INTO console_mfa (username, attempt_window, attempts, accepted_step) VALUES (?, ?, 1, -1)
             ON CONFLICT(username) DO UPDATE SET
               attempts = CASE WHEN console_mfa.attempt_window = excluded.attempt_window THEN console_mfa.attempts + 1 ELSE 1 END,
               attempt_window = excluded.attempt_window
             WHERE console_mfa.attempt_window < excluded.attempt_window
                OR (console_mfa.attempt_window = excluded.attempt_window AND console_mfa.attempts < ?)",
        ).bind(username).bind(window).bind(ATTEMPTS_PER_WINDOW).execute(&self.pool).await?;
        if attempt.rows_affected() != 1 || !totp.check(code, now) {
            return Ok(false);
        }
        let step = (now / STEP_SECONDS) as i64;
        let accepted = sqlx::query(
            "UPDATE console_mfa SET accepted_step = ? WHERE username = ? AND accepted_step < ?",
        )
        .bind(step)
        .bind(username)
        .bind(step)
        .execute(&self.pool)
        .await?;
        Ok(accepted.rows_affected() == 1)
    }
}

async fn open_state(path: &Path) -> Result<SqlitePool, MfaConfigError> {
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        file.mode(0o600);
    }
    match file.open(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let options = SqliteConnectOptions::new()
        .filename(path)
        .busy_timeout(Duration::from_secs(2));
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(3))
        .connect_with(options)
        .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_mfa (
            username TEXT PRIMARY KEY NOT NULL,
            attempt_window INTEGER NOT NULL,
            attempts INTEGER NOT NULL,
            accepted_step INTEGER NOT NULL
        )",
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_totp() -> TOTP {
        TOTP::new(Algorithm::SHA1, 6, 0, STEP_SECONDS, vec![42; 20]).unwrap()
    }

    async fn fixture(path: &Path) -> Mfa {
        Mfa {
            secrets: HashMap::from([("alice".to_owned(), test_totp())]),
            pool: open_state(path).await.unwrap(),
        }
    }

    #[tokio::test]
    async fn mfa_accepts_a_code_only_once_even_after_reopening() {
        let path = std::env::temp_dir().join(format!("mfa-replay-{}.sqlite", uuid::Uuid::new_v4()));
        let mfa = fixture(&path).await;
        let now = 1_800_000_003;
        let code = test_totp().generate(now);
        assert!(!mfa.verify("alice", None, now).await.unwrap());
        assert!(mfa.verify("unenrolled", None, now).await.unwrap());
        let (left, right) = tokio::join!(
            mfa.verify("alice", Some(&code), now),
            mfa.verify("alice", Some(&code), now)
        );
        assert_ne!(left.unwrap(), right.unwrap());
        mfa.pool.close().await;
        let reopened = fixture(&path).await;
        assert!(!reopened.verify("alice", Some(&code), now).await.unwrap());
        let next = now + STEP_SECONDS;
        let code = test_totp().generate(next);
        assert!(reopened.verify("alice", Some(&code), next).await.unwrap());
        reopened.pool.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn mfa_limits_well_formed_attempts_per_account_per_minute() {
        let path =
            std::env::temp_dir().join(format!("mfa-attempts-{}.sqlite", uuid::Uuid::new_v4()));
        let mfa = fixture(&path).await;
        let now = 1_800_000_003;
        let code = test_totp().generate(now);
        let wrong = if code == "000000" { "111111" } else { "000000" };
        for _ in 0..ATTEMPTS_PER_WINDOW {
            assert!(!mfa.verify("alice", Some(wrong), now).await.unwrap());
        }
        assert!(!mfa.verify("alice", Some(&code), now).await.unwrap());
        let later = now + ATTEMPT_WINDOW_SECONDS;
        let code = test_totp().generate(later);
        assert!(mfa.verify("alice", Some(&code), later).await.unwrap());
        mfa.pool.close().await;
        std::fs::remove_file(path).unwrap();
    }
}
