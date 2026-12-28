//! Voicemail data model and error type.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DEFAULT_SAMPLE_RATE: u32 = 8_000;

#[derive(Debug, thiserror::Error)]
pub enum VoicemailError {
    #[error("voicemail io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("voicemail storage error: {0}")]
    Storage(#[from] serde_json::Error),
    #[error("invalid mailbox: {0}")]
    InvalidMailbox(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("unknown stt provider: {0}")]
    Provider(String),
    #[error("stt error: {0}")]
    Stt(String),
    #[error("smtp error: {0}")]
    Smtp(String),
}

/// A voicemail mailbox (extension/owner, notification address and greeting).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mailbox {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    /// Relative WAV file name under the store root, e.g. `greetings/1000.wav`.
    #[serde(default)]
    pub greeting: Option<String>,
    #[serde(default)]
    pub created_at: u64,
}

impl Mailbox {
    pub fn new(id: impl Into<String>, name: impl Into<String>) -> Self {
        let id = id.into();
        let name = name.into();
        let name = if name.trim().is_empty() {
            id.clone()
        } else {
            name
        };
        Self {
            id,
            name,
            email: None,
            greeting: None,
            created_at: unix_now(),
        }
    }

    pub fn with_email(mut self, email: impl Into<String>) -> Self {
        let email = email.into();
        if !email.trim().is_empty() {
            self.email = Some(email);
        }
        self
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// A stored voicemail or reply recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub mailbox: String,
    pub caller: String,
    #[serde(default)]
    pub caller_name: Option<String>,
    pub created_at: u64,
    pub duration_ms: u64,
    pub size_bytes: u64,
    #[serde(default)]
    pub heard: bool,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub transcript: Option<String>,
    #[serde(default)]
    pub email_sent: bool,
    #[serde(default)]
    pub forwarded_from: Option<Uuid>,
    #[serde(default)]
    pub reply_to: Option<Uuid>,
}

impl Message {
    /// Whether the message still counts as "new" for MWI.
    pub fn is_new(&self) -> bool {
        !self.deleted && !self.heard && !self.saved
    }

    /// Whether the message counts as "saved/old" for MWI.
    pub fn is_saved_for_mwi(&self) -> bool {
        !self.deleted && (self.heard || self.saved)
    }
}

/// Message-waiting summary derived from mailbox messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MwiSummary {
    pub mailbox: String,
    pub new_messages: u32,
    pub saved_messages: u32,
    pub waiting: bool,
}

impl MwiSummary {
    pub fn total(&self) -> u32 {
        self.new_messages + self.saved_messages
    }
}
