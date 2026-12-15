//! AI Bridge for real-time bidirectional audio streaming.
//!
//! This module provides:
//! - WebSocket/gRPC audio streaming for STT (Speech-to-Text)
//! - TTS (Text-to-Speech) audio playback
//! - Real-time voice AI agent integration
//! - PCM 16kHz/8kHz audio format conversion

pub mod audio;
pub mod session;
pub mod stt;
pub mod tts;

pub use audio::{AudioConfig, AudioFormat, AudioFrame, PcmConverter};
pub use session::{AiBridgeSession, SessionConfig, SessionEvent, SessionId};
pub use stt::{SttClient, SttConfig, SttEvent, SttProvider};
pub use tts::{TtsClient, TtsConfig, TtsEvent, TtsProvider};

use dashmap::DashMap;
use std::sync::Arc;
use uuid::Uuid;

/// Main AI Bridge managing STT/TTS sessions
pub struct AiBridge {
    sessions: DashMap<SessionId, Arc<AiBridgeSession>>,
    stt_client: Arc<SttClient>,
    tts_client: Arc<TtsClient>,
    default_config: SessionConfig,
}

impl AiBridge {
    /// Create a new AI Bridge
    pub fn new(
        stt_client: SttClient,
        tts_client: TtsClient,
        default_config: SessionConfig,
    ) -> Self {
        Self {
            sessions: DashMap::new(),
            stt_client: Arc::new(stt_client),
            tts_client: Arc::new(tts_client),
            default_config,
        }
    }

    /// Create a new session for a call
    pub async fn create_session(
        &self,
        call_id: Uuid,
        config: Option<SessionConfig>,
    ) -> Result<SessionId, AiBridgeError> {
        let session_id = SessionId::new();
        let session = AiBridgeSession::new(
            session_id,
            call_id,
            config.unwrap_or_else(|| self.default_config.clone()),
            self.stt_client.clone(),
            self.tts_client.clone(),
        )
        .await?;

        self.sessions.insert(session_id, Arc::new(session));
        Ok(session_id)
    }

    /// Get a session by ID
    pub fn get_session(&self, id: &SessionId) -> Option<Arc<AiBridgeSession>> {
        self.sessions.get(id).map(|s| s.clone())
    }

    /// Remove a session
    pub fn remove_session(&self, id: &SessionId) -> bool {
        self.sessions.remove(id).is_some()
    }

    /// Get all active sessions
    pub fn sessions(&self) -> Vec<Arc<AiBridgeSession>> {
        self.sessions.iter().map(|s| s.clone()).collect()
    }

    /// Push audio to a session (from call)
    pub async fn push_audio(
        &self,
        session_id: &SessionId,
        audio: &[i16],
    ) -> Result<(), AiBridgeError> {
        if let Some(session) = self.get_session(session_id) {
            session.push_audio(audio).await
        } else {
            Err(AiBridgeError::SessionNotFound)
        }
    }

    /// Get transcribed text from STT
    pub async fn get_transcript(&self, session_id: &SessionId) -> Option<String> {
        self.get_session(session_id)?.get_transcript().await
    }

    /// Synthesize speech and play to call
    pub async fn speak(&self, session_id: &SessionId, text: &str) -> Result<(), AiBridgeError> {
        if let Some(session) = self.get_session(session_id) {
            session.speak(text).await
        } else {
            Err(AiBridgeError::SessionNotFound)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AiBridgeError {
    #[error("Session not found")]
    SessionNotFound,
    #[error("STT error: {0}")]
    Stt(String),
    #[error("TTS error: {0}")]
    Tts(String),
    #[error("Audio error: {0}")]
    Audio(String),
    #[error("Connection error: {0}")]
    Connection(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_id() {
        let id1 = SessionId::new();
        let id2 = SessionId::new();
        assert_ne!(id1, id2);
    }
}
