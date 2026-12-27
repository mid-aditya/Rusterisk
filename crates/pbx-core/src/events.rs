use crate::model::{
    CallId, CallSession, CallState, ContactBinding, DialogRole, Subscription, SubscriptionState,
};

/// Events emitted on the core event bus. Sent best-effort; a missing subscriber
/// is never an error.
#[derive(Debug, Clone)]
pub enum Event {
    EndpointRegistered(ContactBinding),
    EndpointUnregistered {
        aor: String,
    },
    EndpointContactRemoved {
        aor: String,
        contact: String,
    },
    CallCreated(CallSession),
    CallStateChanged {
        call_id: CallId,
        state: CallState,
    },
    SubscriptionCreated(Subscription),
    SubscriptionStateChanged {
        call_id: CallId,
        local_tag: String,
        state: SubscriptionState,
    },
    SubscriptionTerminated {
        call_id: CallId,
        local_tag: String,
    },
    /// DTMF digit received via SIP INFO (RFC 4733)
    DtmfReceived {
        call_id: CallId,
        digit: char,
        duration_ms: Option<u16>,
        volume: Option<u8>,
    },
    /// Call recording started (WAV path and recording mode).
    RecordingStarted {
        call_id: CallId,
        path: String,
        mode: String,
    },
    /// AI bridge speech-to-text transcript (interim or final).
    AiTranscript {
        call_id: CallId,
        session_id: String,
        text: String,
        is_final: bool,
        confidence: f32,
    },
    /// Caller speech interrupted AI bridge TTS playback (barge-in).
    AiInterrupted {
        call_id: CallId,
        session_id: String,
    },
    /// Dialog state/topology snapshot for registrar/dialog persistence.
    DialogUpdated {
        call_id: CallId,
        local_tag: String,
        remote_tag: Option<String>,
        role: DialogRole,
        state: CallState,
        local_cseq: u32,
        remote_cseq: Option<u32>,
        target: Option<String>,
        remote_addr: String,
        peer_key: String,
        route_target: Option<String>,
        record_file: Option<String>,
    },
    /// Dialog removed (call ended / leg torn down).
    DialogRemoved {
        call_id: CallId,
        local_tag: String,
    },
}
