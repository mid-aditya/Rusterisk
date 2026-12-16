//! `pbx-core` — shared domain model, call/session tracking, endpoint registry,
//! and an in-process event bus. Kept transport-agnostic: no socket code lives here.

pub mod accounts;
pub mod error;
pub mod events;
pub mod model;
pub mod registry;

pub use accounts::{
    Aor, Auth, AuthScheme, Endpoint, EndpointStore, Identify, Trunk, TrunkDirection,
};
pub use error::CoreError;
pub use events::Event;
pub use model::{
    AorId, CallId, CallSession, CallState, ContactBinding, Dialog, DialogError, DialogRole,
    Transport, UacEvent, UasEvent,
};
pub use registry::Registry;
