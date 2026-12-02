//! Fax-over-IP (FoIP) module for T.38 fax reception and PDF conversion.
//!
//! This module provides:
//! - T.38 UDPTL transport for fax over IP
//! - Fax session management
//! - PDF/TIFF conversion from received fax images
//! - Integration with SIP for T.38 negotiation

pub mod gateway;
pub mod image;
pub mod session;
pub mod t30;
pub mod udptl;

pub use gateway::{FaxGateway, FaxGatewayConfig};
use image::{FaxImage, ImageFormat};
pub use session::{FaxSession, FaxSessionConfig, FaxSessionId, FaxState};
pub use t30::{
    constants, HdlcFrame, ModulationScheme, StationRole, T30Capabilities, T30Command, T30Phase,
    T30Session,
};
pub use udptl::{UdptlConfig, UdptlTransport};

use dashmap::DashMap;
use std::sync::Arc;
use uuid::Uuid;

/// Main Fax Gateway managing T.38 fax sessions
pub struct FaxEngine {
    sessions: DashMap<FaxSessionId, Arc<FaxSession>>,
    udptl: Arc<UdptlTransport>,
    gateway: FaxGateway,
}

impl FaxEngine {
    /// Create a new Fax engine
    pub fn new(udptl: UdptlTransport, gateway: FaxGateway) -> Self {
        Self {
            sessions: DashMap::new(),
            udptl: Arc::new(udptl),
            gateway,
        }
    }

    /// Handle incoming T.38 fax session (from SIP INVITE with T.38 SDP)
    pub async fn handle_incoming(
        &self,
        call_id: Uuid,
        _remote_addr: std::net::SocketAddr,
        config: FaxSessionConfig,
    ) -> Result<FaxSessionId, FaxError> {
        let session_id = FaxSessionId::new();
        let session = FaxSession::new(session_id, call_id, config, self.udptl.clone()).await?;

        self.sessions.insert(session_id, Arc::new(session));
        Ok(session_id)
    }

    /// Get a fax session by ID
    pub fn get_session(&self, id: &FaxSessionId) -> Option<Arc<FaxSession>> {
        self.sessions.get(id).map(|s| s.clone())
    }

    /// Remove a completed session
    pub fn remove_session(&self, id: &FaxSessionId) -> bool {
        self.sessions.remove(id).is_some()
    }

    /// Get all active sessions
    pub fn sessions(&self) -> Vec<Arc<FaxSession>> {
        self.sessions.iter().map(|s| s.clone()).collect()
    }

    /// Get the fax gateway for outbound fax
    pub fn gateway(&self) -> &FaxGateway {
        &self.gateway
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FaxError {
    #[error("Session not found")]
    SessionNotFound,
    #[error("UDPTL error: {0}")]
    Udptl(String),
    #[error("Image processing error: {0}")]
    Image(String),
    #[error("PDF generation error: {0}")]
    Pdf(String),
    #[error("SIP negotiation error: {0}")]
    Sip(String),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fax_session_id() {
        let id1 = FaxSessionId::new();
        let id2 = FaxSessionId::new();
        assert_ne!(id1, id2);
    }
}
