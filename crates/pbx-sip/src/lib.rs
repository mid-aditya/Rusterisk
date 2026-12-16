//! `pbx-sip` — sans-I/O SIP message model + parser/serializer, UDP transport,
//! and a registrar/B2BUA-lite handler wired to `pbx-core`.

pub mod digest;
pub mod error;
pub mod handler;
pub mod message;
pub mod security;
pub mod transaction;
pub mod transport;
pub mod trunk;

pub use error::SipError;
pub use handler::{Outbound, SipHandler};
pub use message::{
    cseq_method, parameter, parse_message, uri_user, Header, Method, SipMessage, StartLine,
    SIP_VERSION,
};
pub use security::{
    AclAction, AclRule, Fail2banConfig, RateLimitConfig, RequestDecision, SecurityEvent,
    SecurityPolicy,
};
pub use transaction::{Received, TickResult, TimedOut, TransactionConfig, TransactionLayer};
pub use transport::{UdpTransport, WsTransport};
pub use trunk::{TrunkLimitError, TrunkLimits};
