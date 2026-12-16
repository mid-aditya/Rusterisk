use thiserror::Error;

#[derive(Debug, Error)]
pub enum SipError {
    #[error("malformed SIP message: {0}")]
    Malformed(String),
    #[error("missing or invalid header `{0}`")]
    MissingHeader(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("core error: {0}")]
    Core(#[from] pbx_core::CoreError),
    #[error("no route to `{0}`")]
    NoRoute(String),
    #[error("invalid security rule: {0}")]
    InvalidSecurityRule(String),
    #[error("transport error: {0}")]
    Transport(String),
}
