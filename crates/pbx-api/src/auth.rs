//! Authentication and authorization for API access

use jsonwebtoken::{decode, encode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::RwLock;
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthConfig {
    pub jwt_secret: String,
    pub jwt_expiry_secs: u64,
    pub api_keys: HashMap<String, ApiKeyConfig>,
    pub enable_tls: bool,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            jwt_secret: "change-me-in-production".to_string(),
            jwt_expiry_secs: 3600, // 1 hour
            api_keys: HashMap::new(),
            enable_tls: false,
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
    pub exp: u64, // Expiration time
    pub iat: u64, // Issued at
}

pub struct AuthManager {
    config: AuthConfig,
    encoding_key: EncodingKey,
    decoding_key: DecodingKey,
    api_keys: Arc<RwLock<HashMap<String, ApiKeyConfig>>>,
}

impl AuthManager {
    pub fn new(config: AuthConfig) -> Self {
        let encoding_key = EncodingKey::from_secret(config.jwt_secret.as_bytes());
        let decoding_key = DecodingKey::from_secret(config.jwt_secret.as_bytes());
        let api_keys = Arc::new(RwLock::new(config.api_keys.clone()));

        Self {
            config,
            encoding_key,
            decoding_key,
            api_keys,
        }
    }

    pub fn create_token(
        &self,
        user_id: &str,
        name: &str,
        permissions: Vec<String>,
    ) -> Result<String, jsonwebtoken::errors::Error> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let claims = Claims {
            sub: user_id.to_string(),
            name: name.to_string(),
            permissions,
            exp: now + self.config.jwt_expiry_secs,
            iat: now,
        };

        encode(&Header::default(), &claims, &self.encoding_key)
    }

    pub fn verify_token(&self, token: &str) -> Result<Claims, jsonwebtoken::errors::Error> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.validate_exp = true;

        let token_data = decode::<Claims>(token, &self.decoding_key, &validation)?;
        Ok(token_data.claims)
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

    pub fn config(&self) -> &AuthConfig {
        &self.config
    }
}
