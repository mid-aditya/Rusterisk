use std::collections::HashMap;
use std::time::Duration;

use ldap3::{LdapConnAsync, LdapConnSettings};
use serde::Deserialize;
use tokio::sync::Semaphore;

use crate::auth::Role;

const BIND_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONCURRENT_BINDS: usize = 8;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LdapAuthConfig {
    pub url: String,
    #[serde(rename = "user")]
    pub users: Vec<LdapUserConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LdapUserConfig {
    pub username: String,
    pub bind_dn: String,
    #[serde(default)]
    pub name: String,
    pub role: Role,
}

#[derive(Debug, thiserror::Error)]
pub enum LdapConfigError {
    #[error("LDAP URL must be ldaps://host[:port] without credentials, path, query, or fragment")]
    Url,
    #[error("LDAP requires at least one explicitly configured user")]
    NoUsers,
    #[error("invalid LDAP username or bind identity")]
    User,
    #[error("duplicate console username '{0}'")]
    DuplicateUser(String),
}

pub(crate) struct LdapAuth {
    url: reqwest::Url,
    users: HashMap<String, LdapUserConfig>,
    available: Semaphore,
}

impl LdapAuth {
    pub(crate) fn new(
        config: LdapAuthConfig,
        has_local_user: impl Fn(&str) -> bool,
    ) -> Result<Self, LdapConfigError> {
        let url = reqwest::Url::parse(&config.url).map_err(|_| LdapConfigError::Url)?;
        if url.scheme() != "ldaps"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
            || url.port() == Some(0)
        {
            return Err(LdapConfigError::Url);
        }
        if config.users.is_empty() {
            return Err(LdapConfigError::NoUsers);
        }
        let mut users = HashMap::new();
        for mut user in config.users {
            if user.username.is_empty()
                || user.username.len() > 128
                || user
                    .username
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
                || user.bind_dn.trim().is_empty()
                || user.bind_dn.len() > 2048
                || user.bind_dn.chars().any(char::is_control)
            {
                return Err(LdapConfigError::User);
            }
            if users.contains_key(&user.username) || has_local_user(&user.username) {
                return Err(LdapConfigError::DuplicateUser(user.username));
            }
            if user.name.trim().is_empty() {
                user.name.clone_from(&user.username);
            }
            users.insert(user.username.clone(), user);
        }
        Ok(Self {
            url,
            users,
            available: Semaphore::new(MAX_CONCURRENT_BINDS),
        })
    }

    pub(crate) fn user(&self, username: &str) -> Option<&LdapUserConfig> {
        self.users.get(username)
    }

    pub(crate) async fn verify(&self, user: &LdapUserConfig, password: &str) -> bool {
        // An empty password can request an unauthenticated LDAP bind.
        if password.is_empty() || password.len() > 4096 {
            return false;
        }
        let Ok(_permit) = self.available.try_acquire() else {
            return false;
        };
        matches!(
            tokio::time::timeout(BIND_TIMEOUT, async {
                let settings = LdapConnSettings::new().set_conn_timeout(BIND_TIMEOUT);
                let (conn, mut ldap) =
                    LdapConnAsync::from_url_with_settings(settings, &self.url).await?;
                tokio::spawn(async move {
                    let _ = conn.drive().await;
                });
                let result = ldap.simple_bind(&user.bind_dn, password).await?;
                result.success().map(|_| ())
            })
            .await,
            Ok(Ok(()))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> LdapAuthConfig {
        LdapAuthConfig {
            url: url.into(),
            users: vec![LdapUserConfig {
                username: "directory-user".into(),
                bind_dn: "uid=directory-user,ou=people,dc=example,dc=org".into(),
                name: String::new(),
                role: Role::Viewer,
            }],
        }
    }

    #[test]
    fn only_explicit_ldaps_endpoint_and_unique_accounts_are_accepted() {
        for url in [
            "ldap://example.org",
            "ldapi:///",
            "ldaps://user:pass@example.org",
            "ldaps://example.org/base",
            "ldaps://example.org/?name=x",
            "ldaps://example.org/#fragment",
            "ldaps://example.org:0",
        ] {
            assert!(
                matches!(
                    LdapAuth::new(config(url), |_| false),
                    Err(LdapConfigError::Url)
                ),
                "{url}"
            );
        }
        assert!(matches!(
            LdapAuth::new(config("ldaps://example.org"), |_| true),
            Err(LdapConfigError::DuplicateUser(_))
        ));
        let auth = LdapAuth::new(config("ldaps://example.org:636"), |_| false).unwrap();
        assert!(auth.user("unknown").is_none());
        assert_eq!(auth.user("directory-user").unwrap().name, "directory-user");
    }

    #[tokio::test]
    async fn ldap_empty_password_is_never_sent_to_directory() {
        let auth = LdapAuth::new(config("ldaps://example.org"), |_| false).unwrap();
        assert!(!auth.verify(auth.user("directory-user").unwrap(), "").await);
        assert_eq!(auth.available.available_permits(), MAX_CONCURRENT_BINDS);
    }
}
