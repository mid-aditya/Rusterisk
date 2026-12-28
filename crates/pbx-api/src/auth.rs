//! Authentication and role-based access control for API and console access.

use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;

use crate::ldap::{LdapAuth, LdapAuthConfig, LdapConfigError};
use crate::mfa::{Mfa, MfaConfig, MfaConfigError};

const WILDCARD_PERMISSION: &str = "*";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Admin,
    Supervisor,
    Agent,
    Viewer,
}

impl Role {
    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Role::Admin),
            "supervisor" | "operator" => Some(Role::Supervisor),
            "agent" => Some(Role::Agent),
            "viewer" => Some(Role::Viewer),
            _ => None,
        }
    }

    pub fn as_token(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Supervisor => "supervisor",
            Role::Agent => "agent",
            Role::Viewer => "viewer",
        }
    }

    pub fn permissions(self) -> Vec<String> {
        let permissions: &[&str] = match self {
            Role::Admin => &[WILDCARD_PERMISSION],
            Role::Supervisor => &[
                "calls:read",
                "calls:write",
                "queues:read",
                "queues:write",
                "agents:read",
                "agents:write",
                "cdrs:read",
                "transcripts:read",
                "voicemail:read",
                "voicemail:write",
                "webhooks:read",
                "webhooks:write",
                "metrics:read",
                "console:access",
                "phone:use",
            ],
            Role::Agent => &[
                "calls:read",
                "calls:write",
                "queues:read",
                "agents:read",
                "cdrs:read",
                "transcripts:read",
                "voicemail:read",
                "voicemail:write",
                "console:access",
                "phone:use",
            ],
            Role::Viewer => &[
                "calls:read",
                "queues:read",
                "agents:read",
                "cdrs:read",
                "transcripts:read",
                "voicemail:read",
                "console:access",
            ],
        };
        permissions.iter().map(|item| item.to_string()).collect()
    }
}

fn default_role() -> Role {
    Role::Viewer
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserConfig {
    pub username: String,
    pub password: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_role")]
    pub role: Role,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub jwt_expiry_secs: u64,
    pub api_keys: HashMap<String, ApiKeyConfig>,
    pub enable_tls: bool,
    #[serde(default)]
    pub users: HashMap<String, UserConfig>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            jwt_secret: "change-me-in-production".to_string(),
            jwt_expiry_secs: 3600,
            api_keys: HashMap::new(),
            enable_tls: false,
            users: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyConfig {
    pub name: String,
    pub permissions: Vec<String>,
    pub rate_limit: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims {
    pub sub: String,  // Subject (user ID)
    pub name: String, // User name
    pub permissions: Vec<String>,
    #[serde(default)]
    pub role: Option<Role>,
    pub exp: u64, // Expiration time
    pub iat: u64, // Issued at
}

impl Claims {
    pub fn allows(&self, permission: &str) -> bool {
        self.permissions
            .iter()
            .any(|item| item == WILDCARD_PERMISSION || item == permission)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("invalid username or password")]
    InvalidCredentials,
    #[error("token error: {0}")]
    Token(String),
}

pub struct AuthManager {
    config: AuthConfig,
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    api_keys: Arc<RwLock<HashMap<String, ApiKeyConfig>>>,
    users: Arc<RwLock<HashMap<String, UserConfig>>>,
    ldap: Option<LdapAuth>,
    mfa: Option<Mfa>,
}

impl AuthManager {
    pub fn new(config: AuthConfig) -> Self {
        let encoding_key = EncodingKey::from_secret(config.jwt_secret.as_bytes());
        let decoding_key = DecodingKey::from_secret(config.jwt_secret.as_bytes());
        let api_keys = Arc::new(RwLock::new(config.api_keys.clone()));
        let users = Arc::new(RwLock::new(config.users.clone()));

        Self {
            config,
            encoding_key,
            decoding_key,
            api_keys,
            users,
            ldap: None,
            mfa: None,
        }
    }

    pub fn with_ldap(mut self, config: LdapAuthConfig) -> Result<Self, LdapConfigError> {
        self.ldap = Some(LdapAuth::new(config, |username| {
            self.config.users.contains_key(username)
        })?);
        Ok(self)
    }

    pub async fn with_mfa(mut self, config: MfaConfig) -> Result<Self, MfaConfigError> {
        self.mfa = Some(
            Mfa::open(config, |username| {
                self.config.users.contains_key(username)
                    || self
                        .ldap
                        .as_ref()
                        .is_some_and(|ldap| ldap.user(username).is_some())
            })
            .await?,
        );
        Ok(self)
    }

    fn unix_now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0)
    }

    fn build_claims(
        &self,
        user_id: &str,
        name: &str,
        permissions: Vec<String>,
        role: Option<Role>,
    ) -> Claims {
        let now = Self::unix_now();
        Claims {
            sub: user_id.to_string(),
            name: name.to_string(),
            permissions,
            role,
            exp: now + self.config.jwt_expiry_secs,
            iat: now,
        }
    }

    fn encode_claims(&self, claims: &Claims) -> Result<String, jsonwebtoken::errors::Error> {
        encode(&Header::default(), claims, &self.encoding_key)
    }

    pub fn create_token(
        &self,
        user_id: &str,
        name: &str,
        permissions: Vec<String>,
    ) -> Result<String, jsonwebtoken::errors::Error> {
        let claims = self.build_claims(user_id, name, permissions, None);
        self.encode_claims(&claims)
    }

    pub fn create_role_token(
        &self,
        user_id: &str,
        name: &str,
        role: Role,
    ) -> Result<String, jsonwebtoken::errors::Error> {
        let claims = self.build_claims(user_id, name, role.permissions(), Some(role));
        self.encode_claims(&claims)
    }

    pub fn verify_token(&self, token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = true;

        let token_data = decode::<Claims>(token, &self.decoding_key, &validation)?;
        Ok(token_data.claims)
    }

    pub async fn login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(String, Claims), AuthError> {
        self.login_with_code(username, password, None).await
    }

    pub async fn login_with_code(
        &self,
        username: &str,
        password: &str,
        code: Option<&str>,
    ) -> Result<(String, Claims), AuthError> {
        if let Some((ldap, user)) = self
            .ldap
            .as_ref()
            .and_then(|ldap| ldap.user(username).map(|user| (ldap, user)))
        {
            if !ldap.verify(user, password).await {
                return Err(AuthError::InvalidCredentials);
            }
            return self
                .issue_login(&user.username, &user.name, user.role, code)
                .await;
        }
        let user = {
            let users = self.users.read().await;
            users.get(username).cloned()
        };
        let user = user.ok_or(AuthError::InvalidCredentials)?;
        if !constant_time_eq(user.password.as_bytes(), password.as_bytes()) {
            return Err(AuthError::InvalidCredentials);
        }
        self.issue_login(&user.username, &user.name, user.role, code)
            .await
    }

    async fn issue_login(
        &self,
        username: &str,
        name: &str,
        role: Role,
        code: Option<&str>,
    ) -> Result<(String, Claims), AuthError> {
        if let Some(mfa) = &self.mfa {
            match mfa.verify(username, code, Self::unix_now()).await {
                Ok(true) => {}
                Ok(false) => return Err(AuthError::InvalidCredentials),
                Err(_) => {
                    tracing::warn!("console MFA state unavailable");
                    return Err(AuthError::InvalidCredentials);
                }
            }
        }
        let claims = self.build_claims(username, name, role.permissions(), Some(role));
        let token = self
            .encode_claims(&claims)
            .map_err(|error| AuthError::Token(error.to_string()))?;
        Ok((token, claims))
    }

    pub async fn authenticate(
        &self,
        bearer: Option<&str>,
        api_key: Option<&str>,
        query_token: Option<&str>,
    ) -> Option<Claims> {
        for token in [bearer, query_token].into_iter().flatten() {
            if let Ok(claims) = self.verify_token(token) {
                return Some(claims);
            }
        }
        for key in [api_key, bearer].into_iter().flatten() {
            if let Some(config) = self.validate_api_key(key).await {
                let now = Self::unix_now();
                return Some(Claims {
                    sub: format!("api-key:{}", config.name),
                    name: config.name,
                    permissions: config.permissions,
                    role: None,
                    exp: now + self.config.jwt_expiry_secs,
                    iat: now,
                });
            }
        }
        None
    }

    pub async fn validate_api_key(&self, api_key: &str) -> Option<ApiKeyConfig> {
        self.api_keys.read().await.get(api_key).cloned()
    }

    pub async fn add_api_key(&self, key: String, config: ApiKeyConfig) {
        self.api_keys.write().await.insert(key, config);
    }

    pub async fn remove_api_key(&self, key: &str) {
        self.api_keys.write().await.remove(key);
    }

    pub async fn add_user(&self, user: UserConfig) {
        self.users.write().await.insert(user.username.clone(), user);
    }

    pub fn config(&self) -> &AuthConfig {
        &self.config
    }
}

pub(crate) fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right.iter())
        .fold(0u8, |acc, (left, right)| acc | (left ^ right))
        == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager_with_users() -> AuthManager {
        let mut config = AuthConfig::default();
        config.jwt_secret = "test-secret".to_string();
        config.users.insert(
            "alice".to_string(),
            UserConfig {
                username: "alice".to_string(),
                password: "s3cret".to_string(),
                name: "Alice".to_string(),
                role: Role::Agent,
            },
        );
        config.users.insert(
            "victor".to_string(),
            UserConfig {
                username: "victor".to_string(),
                password: "view".to_string(),
                name: "Victor".to_string(),
                role: Role::Viewer,
            },
        );
        config.api_keys.insert(
            "rk_test".to_string(),
            ApiKeyConfig {
                name: "crm".to_string(),
                permissions: vec!["calls:read".to_string(), "cdrs:read".to_string()],
                rate_limit: None,
            },
        );
        AuthManager::new(config)
    }

    #[test]
    fn roles_map_to_expected_permissions() {
        let admin = Claims {
            sub: "a".to_string(),
            name: "a".to_string(),
            permissions: Role::Admin.permissions(),
            role: Some(Role::Admin),
            exp: 0,
            iat: 0,
        };
        assert!(admin.allows("config:write"));
        assert!(admin.allows("anything"));

        let viewer = Claims {
            permissions: Role::Viewer.permissions(),
            ..admin.clone()
        };
        assert!(viewer.allows("calls:read"));
        assert!(!viewer.allows("calls:write"));
        assert!(!viewer.allows("phone:use"));
        assert!(!viewer.allows("config:read"));

        let agent = Claims {
            permissions: Role::Agent.permissions(),
            ..admin.clone()
        };
        assert!(agent.allows("calls:write"));
        assert!(agent.allows("phone:use"));
        assert!(!agent.allows("queues:write"));
        assert!(!agent.allows("webhooks:read"));

        let supervisor = Claims {
            permissions: Role::Supervisor.permissions(),
            ..admin
        };
        assert!(supervisor.allows("queues:write"));
        assert!(supervisor.allows("webhooks:write"));
        assert!(!supervisor.allows("config:write"));

        assert_eq!(Role::from_token("admin"), Some(Role::Admin));
        assert_eq!(Role::from_token("operator"), Some(Role::Supervisor));
        assert_eq!(Role::from_token("nobody"), None);
        assert_eq!(Role::Supervisor.as_token(), "supervisor");
    }

    #[tokio::test]
    async fn login_issues_role_token_and_rejects_bad_password() {
        let auth = manager_with_users();
        let (token, claims) = auth.login("alice", "s3cret").await.expect("login works");
        assert_eq!(claims.sub, "alice");
        assert_eq!(claims.role, Some(Role::Agent));
        assert!(claims.allows("calls:write"));

        let verified = auth.verify_token(&token).expect("token verifies");
        assert_eq!(verified.name, "Alice");
        assert_eq!(verified.role, Some(Role::Agent));
        assert!(matches!(
            auth.login("alice", "wrong").await,
            Err(AuthError::InvalidCredentials)
        ));
        assert!(matches!(
            auth.login("missing", "s3cret").await,
            Err(AuthError::InvalidCredentials)
        ));
    }

    #[tokio::test]
    async fn ldap_account_does_not_fall_back_to_local_password() {
        let auth = manager_with_users()
            .with_ldap(LdapAuthConfig {
                url: "ldaps://directory.example.org:636".into(),
                users: vec![crate::LdapUserConfig {
                    username: "ldap-user".into(),
                    bind_dn: "uid=ldap-user,dc=example,dc=org".into(),
                    name: String::new(),
                    role: Role::Viewer,
                }],
            })
            .unwrap();
        auth.add_user(UserConfig {
            username: "ldap-user".into(),
            password: String::new(),
            name: "Local shadow account".into(),
            role: Role::Admin,
        })
        .await;
        assert!(matches!(
            auth.login("ldap-user", "").await,
            Err(AuthError::InvalidCredentials)
        ));
        assert_eq!(
            auth.login("alice", "s3cret").await.unwrap().1.role,
            Some(Role::Agent)
        );
    }

    #[tokio::test]
    async fn authenticate_accepts_jwt_query_token_and_api_key() {
        let auth = manager_with_users();
        let (token, _) = auth.login("victor", "view").await.expect("login works");
        let by_bearer = auth
            .authenticate(Some(&token), None, None)
            .await
            .expect("bearer token");
        assert_eq!(by_bearer.sub, "victor");

        let by_query = auth
            .authenticate(None, None, Some(&token))
            .await
            .expect("query token");
        assert_eq!(by_query.sub, "victor");

        let by_key = auth
            .authenticate(None, Some("rk_test"), None)
            .await
            .expect("api key");
        assert_eq!(by_key.name, "crm");
        assert!(by_key.allows("calls:read"));
        assert!(!by_key.allows("calls:write"));
        assert!(auth
            .authenticate(Some("bad"), Some("bad"), None)
            .await
            .is_none());

        let legacy = auth
            .create_token("svc", "svc", vec!["calls:read".to_string()])
            .expect("legacy token");
        let claims = auth.verify_token(&legacy).expect("legacy verifies");
        assert_eq!(claims.role, None);
        assert!(claims.allows("calls:read"));
    }
}
