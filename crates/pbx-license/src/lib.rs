//! `pbx-license` — offline-signed licensing, trial, grace and expiry evaluation.

pub mod claims;
pub mod crypto;
pub mod manager;

pub use claims::{LicenseClaims, LicenseLimits};
pub use crypto::{
    parse_public_key_hex, sign_token, verify_token, LicenseError, LicenseKeypair, TOKEN_PREFIX,
};
pub use manager::{
    load_or_record_trial_start, load_token_file, read_trial_started_at, save_token_file,
    write_trial_started_at, LicenseBlock, LicenseEvaluation, LicenseManager, LicensePolicy,
    LicenseStatus,
};
