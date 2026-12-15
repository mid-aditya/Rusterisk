//! `pbx-core` — shared domain model, call/session tracking, endpoint registry,
//! and an in-process event bus. Kept transport-agnostic: no socket code lives here.

pub mod error;
pub mod events;
pub mod model;
pub mod registry;

pub use error::CoreError;
pub use events::Event;
pub use model::{
    Aor, CallId, CallSession, CallState, Dialog, DialogError, DialogRole, Endpoint, Transport,
    UacEvent, UasEvent,
};
pub use registry::Registry;
