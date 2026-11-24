use std::net::SocketAddr;
use std::time::{Duration, SystemTime};

use uuid::Uuid;

/// Address-of-record key. Phase 1 keys on the user part only (e.g. `alice`).
///
/// ponytail: single-domain, user-only routing. Upgrade path: full
/// `sip:user@host` URI keying with domain/Host awareness when multi-domain
/// routing is needed.
pub type Aor = String;

/// SIP Call-ID string.
pub type CallId = String;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

/// A registered SIP endpoint (device/softphone).
#[derive(Debug, Clone)]
pub struct Endpoint {
    /// User part registered (e.g. `alice`).
    pub aor: Aor,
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

impl Endpoint {
    pub fn expires_at(&self) -> SystemTime {
        self.registered_at + Duration::from_secs(u64::from(self.expires))
    }

    pub fn is_expired(&self) -> bool {
        SystemTime::now() >= self.expires_at()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallState {
    Trying,
    Proceeding,
    Ringing,
    Established,
    Terminated,
}

/// A high-level call session, tracked with a UUIDv7 id for observability and
/// future persistence.
#[derive(Debug, Clone)]
pub struct CallSession {
    pub id: Uuid,
    pub call_id: CallId,
    pub from: Aor,
    pub to: Aor,
    pub state: CallState,
}

impl CallSession {
    pub fn new(call_id: CallId, from: Aor, to: Aor) -> Self {
        Self {
            id: Uuid::now_v7(),
            call_id,
            from,
            to,
            state: CallState::Trying,
        }
    }
}
