//! Signed license claims: customer, edition, validity window, features and limits.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LicenseLimits {
    #[serde(default)]
    pub max_concurrent_calls: Option<u32>,
    #[serde(default)]
    pub max_endpoints: Option<u32>,
    #[serde(default)]
    pub max_tenants: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LicenseClaims {
    pub license_id: String,
    pub customer: String,
    #[serde(default = "default_edition")]
    pub edition: String,
    pub issued_at: i64,
    #[serde(default)]
    pub not_before: Option<i64>,
    #[serde(default)]
    pub expires_at: Option<i64>,
    #[serde(default)]
    pub features: Vec<String>,
    #[serde(default)]
    pub limits: LicenseLimits,
}

fn default_edition() -> String {
    "standard".to_string()
}

impl LicenseClaims {
    pub fn new(
        license_id: impl Into<String>,
        customer: impl Into<String>,
        issued_at: i64,
        expires_at: Option<i64>,
    ) -> Self {
        Self {
            license_id: license_id.into(),
            customer: customer.into(),
            edition: default_edition(),
            issued_at,
            not_before: None,
            expires_at,
            features: Vec::new(),
            limits: LicenseLimits::default(),
        }
    }

    pub fn has_feature(&self, feature: &str) -> bool {
        self.features
            .iter()
            .any(|item| item.eq_ignore_ascii_case(feature))
    }
}
