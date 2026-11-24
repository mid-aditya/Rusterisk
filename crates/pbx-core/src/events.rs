use crate::model::{CallId, CallSession, CallState, Endpoint};

/// Events emitted on the core event bus. Sent best-effort; a missing subscriber
/// is never an error.
#[derive(Debug, Clone)]
pub enum Event {
    EndpointRegistered(Endpoint),
    EndpointUnregistered { aor: String },
    CallCreated(CallSession),
    CallStateChanged { call_id: CallId, state: CallState },
}
