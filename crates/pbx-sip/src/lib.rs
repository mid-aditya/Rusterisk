//! `pbx-sip` — sans-I/O SIP message model + parser/serializer, UDP transport,
//! and a registrar/B2BUA-lite handler wired to `pbx-core`.

pub mod digest;
pub mod drain;
pub mod dtmf;
pub mod error;
pub mod handler;
pub mod ivr;
pub mod message;
pub mod negotiation;
pub mod router;
pub mod security;
pub mod tenant;
pub mod tls;
pub mod transaction;
pub mod transport;
pub mod trunk;

pub use drain::DrainController;
pub use error::SipError;
pub use handler::{
    CallControlError, DialplanOptions, OriginateOutcome, Outbound, SharedCallAdmission, SipHandler,
};
pub use message::{
    cseq_method, parameter, parse_message, uri_user, Header, Method, SipMessage, StartLine,
    SIP_VERSION,
};
pub use router::{
    RouteWebhookRequest, RouteWebhookResponse, RouterError, WebhookRouter, WebhookRouterConfig,
};
pub use security::{
    AclAction, AclRule, Fail2banConfig, RateLimitConfig, RequestDecision, SecurityEvent,
    SecurityPolicy,
};
pub use tls::{load_server_config, ReloadableTlsAcceptor};
pub use transaction::{Received, TickResult, TimedOut, TransactionConfig, TransactionLayer};
pub use transport::{
    split_sip_messages, InboundMessage, TransportHub, TransportHubConfig, UdpTransport, WsTransport,
};
pub use trunk::{TrunkLimitError, TrunkLimits};
