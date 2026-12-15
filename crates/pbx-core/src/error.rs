use thiserror::Error;

/// Errors surfaced by the core domain layer.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("endpoint `{0}` is not registered")]
    EndpointNotFound(String),
    #[error("endpoint `{0}` is already registered")]
    EndpointAlreadyRegistered(String),
    #[error("call `{0}` does not exist")]
    CallNotFound(String),
    #[error("invalid address-of-record `{0}`")]
    InvalidAor(String),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("internal error: {0}")]
    Internal(String),
}
