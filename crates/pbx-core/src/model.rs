use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Address-of-record key. Phase 1 keys on the user part only (e.g. `alice`).
///
/// ponytail: single-domain, user-only routing. Upgrade path: full
/// `sip:user@host` URI keying with domain/Host awareness when multi-domain
/// routing is needed.
pub type AorId = String;

/// SIP Call-ID string.
pub type CallId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Transport {
    Udp,
    Tcp,
    Tls,
    Ws,
}

impl Transport {
    pub fn as_sip_token(self) -> &'static str {
        match self {
            Transport::Udp => "UDP",
            Transport::Tcp => "TCP",
            Transport::Tls => "TLS",
            Transport::Ws => "WS",
        }
    }
}

/// A registered contact binding (device/softphone) under an AOR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContactBinding {
    /// User part registered (e.g. `alice`).
    pub aor: AorId,
    /// Raw `Contact` header value from `REGISTER`.
    pub contact: String,
    pub transport: Transport,
    /// Socket address the `REGISTER` arrived from; used as the next-hop for
    /// routing in Phase 1.
    pub source: SocketAddr,
    /// Registration lifetime in seconds.
    pub expires: u32,
    pub registered_at: SystemTime,
}

impl ContactBinding {
    pub fn expires_at(&self) -> SystemTime {
        self.registered_at + Duration::from_secs(u64::from(self.expires))
    }

    pub fn is_expired(&self) -> bool {
        SystemTime::now() >= self.expires_at()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CallState {
    /// Initial state after INVITE sent (UAC) or received (UAS)
    Trying,
    /// 1xx provisional response sent/received (no 180)
    Proceeding,
    /// 180 Ringing sent/received
    Ringing,
    /// 2xx response sent/received — dialog established
    Established,
    /// Dialog terminated (BYE, error, timeout)
    Terminated,
}

/// Dialog role per RFC 3261.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum DialogRole {
    /// User Agent Client (caller)
    Uac,
    /// User Agent Server (callee)
    Uas,
}

/// Dialog state machine per RFC 3261.
///
/// A dialog is identified by Call-ID + local tag + remote tag.
/// State transitions differ for UAC vs UAS.
#[derive(Debug, Clone)]
pub struct Dialog {
    pub call_id: CallId,
    pub local_tag: String,
    pub remote_tag: Option<String>,
    pub role: DialogRole,
    pub state: CallState,
    /// CSeq for the local side (incremented per request)
    pub local_cseq: u32,
    /// CSeq for the remote side (tracked for validation)
    pub remote_cseq: Option<u32>,
    /// Target URI for routing (Record-Route / Contact)
    pub target: Option<String>,
    /// Route set from Record-Route headers
    pub route_set: Vec<String>,
    /// Session description (SDP) for media negotiation
    pub local_sdp: Option<String>,
    pub remote_sdp: Option<String>,
}

impl Dialog {
    /// Create a new UAC dialog (outbound INVITE).
    pub fn new_uac(call_id: CallId, local_tag: String, local_cseq: u32) -> Self {
        Self {
            call_id,
            local_tag,
            remote_tag: None,
            role: DialogRole::Uac,
            state: CallState::Trying,
            local_cseq,
            remote_cseq: None,
            target: None,
            route_set: Vec::new(),
            local_sdp: None,
            remote_sdp: None,
        }
    }

    /// Create a new UAS dialog (inbound INVITE).
    pub fn new_uas(
        call_id: CallId,
        remote_tag: String,
        remote_cseq: u32,
        local_tag: String,
    ) -> Self {
        Self {
            call_id,
            local_tag,
            remote_tag: Some(remote_tag),
            role: DialogRole::Uas,
            state: CallState::Trying,
            local_cseq: 0,
            remote_cseq: Some(remote_cseq),
            target: None,
            route_set: Vec::new(),
            local_sdp: None,
            remote_sdp: None,
        }
    }

    /// Apply a state transition for UAC role.
    pub fn uac_transition(&mut self, event: UacEvent) -> Result<CallState, DialogError> {
        use CallState::*;
        use UacEvent::*;

        let new_state = match (self.state, event) {
            // Trying/Proceeding -> Proceeding/Ringing on 1xx
            (Trying | Proceeding, Provisional(code)) if code < 200 => {
                if code == 180 {
                    Ringing
                } else {
                    Proceeding
                }
            }
            // Ringing -> Ringing on additional 180 (idempotent)
            (Ringing, Provisional(180)) => Ringing,
            // Trying/Proceeding/Ringing -> Established on 2xx
            (Trying | Proceeding | Ringing, Success) => Established,
            // Trying/Proceeding/Ringing -> Terminated on error
            (Trying | Proceeding | Ringing, ErrorResponse(_)) => Terminated,
            // Established -> Terminated on BYE
            (Established, ByeSent | ByeReceived) => Terminated,
            // Established -> Terminated on error (481, 408, etc.)
            (Established, ErrorResponse(_)) => Terminated,
            // Terminal state - no transitions
            (Terminated, _) => return Err(DialogError::InvalidTransition),
            // Invalid transitions
            _ => return Err(DialogError::InvalidTransition),
        };

        self.state = new_state;
        Ok(new_state)
    }

    /// Apply a state transition for UAS role.
    pub fn uas_transition(&mut self, event: UasEvent) -> Result<CallState, DialogError> {
        use CallState::*;
        use UasEvent::*;

        let new_state = match (self.state, event) {
            // Trying/Proceeding -> Proceeding/Ringing on sending 1xx
            (Trying | Proceeding, SendProvisional(code)) if code < 200 => {
                if code == 180 {
                    Ringing
                } else {
                    Proceeding
                }
            }
            // Ringing -> Ringing on additional 180 (idempotent)
            (Ringing, SendProvisional(180)) => Ringing,
            // Trying/Proceeding/Ringing -> Established on sending 2xx
            (Trying | Proceeding | Ringing, SendSuccess) => Established,
            // Trying/Proceeding/Ringing -> Terminated on sending error
            (Trying | Proceeding | Ringing, SendErrorResponse(_)) => Terminated,
            // Established -> Terminated on BYE
            (Established, ByeSent | ByeReceived) => Terminated,
            // Established -> Terminated on error
            (Established, SendErrorResponse(_)) => Terminated,
            // Terminal state - no transitions
            (Terminated, _) => return Err(DialogError::InvalidTransition),
            // Invalid transitions
            _ => return Err(DialogError::InvalidTransition),
        };

        self.state = new_state;
        Ok(new_state)
    }

    /// Check if dialog can accept a request with given CSeq.
    pub fn validate_cseq(&self, method: &str, cseq: u32) -> Result<(), DialogError> {
        match self.role {
            DialogRole::Uac => {
                // For UAC, we track remote CSeq
                if let Some(remote) = self.remote_cseq {
                    if cseq <= remote {
                        return Err(DialogError::InvalidCSeq);
                    }
                }
                Ok(())
            }
            DialogRole::Uas => {
                // For UAS, we track local CSeq for responses
                if cseq <= self.local_cseq && method != "ACK" {
                    return Err(DialogError::InvalidCSeq);
                }
                Ok(())
            }
        }
    }
}

/// Events that trigger UAC dialog state transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UacEvent {
    Provisional(u16),   // 1xx response received
    Success,            // 2xx response received
    ErrorResponse(u16), // 3xx-6xx response received
    ByeSent,            // Local BYE sent
    ByeReceived,        // Remote BYE received
}

/// Events that trigger UAS dialog state transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UasEvent {
    SendProvisional(u16),   // Sending 1xx response
    SendSuccess,            // Sending 2xx response
    SendErrorResponse(u16), // Sending 3xx-6xx response
    ByeSent,                // Local BYE sent
    ByeReceived,            // Remote BYE received
}

/// Subscription state per RFC 3265 (SIP Events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubscriptionState {
    /// Subscription is pending (awaiting NOTIFY)
    Pending,
    /// Subscription is active
    Active,
    /// Subscription was terminated
    Terminated,
}

/// Subscription dialog for SIP Events (e.g., REFER attended transfer).
#[derive(Debug, Clone)]
pub struct Subscription {
    pub call_id: CallId,
    pub local_tag: String,
    pub remote_tag: String,
    pub event: String, // e.g., "refer"
    pub state: SubscriptionState,
    pub expires: u32,
    pub remote_contact: String,
}

/// Dialog state machine errors.
#[derive(Debug, thiserror::Error)]
pub enum DialogError {
    #[error("invalid state transition")]
    InvalidTransition,
    #[error("invalid CSeq")]
    InvalidCSeq,
    #[error("dialog not found")]
    NotFound,
    #[error("tag mismatch")]
    TagMismatch,
}

impl From<DialogError> for crate::error::CoreError {
    fn from(e: DialogError) -> Self {
        crate::error::CoreError::Internal(e.to_string())
    }
}

/// A high-level call session, tracked with a UUIDv7 id for observability and
/// future persistence.
#[derive(Debug, Clone)]
pub struct CallSession {
    pub id: Uuid,
    pub call_id: CallId,
    pub from: AorId,
    pub to: AorId,
    pub state: CallState,
}

impl CallSession {
    pub fn new(call_id: CallId, from: AorId, to: AorId) -> Self {
        Self {
            id: Uuid::now_v7(),
            call_id,
            from,
            to,
            state: CallState::Trying,
        }
    }
}
