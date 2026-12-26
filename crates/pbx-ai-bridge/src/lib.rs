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
    pub fn default_config(&self) -> &SessionConfig {
        &self.default_config
    }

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
    use std::time::Duration;

    #[test]
    fn test_session_id() {
        let id1 = SessionId::new();
        let id2 = SessionId::new();
        assert_ne!(id1, id2);
    }

    #[tokio::test]
    async fn push_audio_reaches_stt_and_emits_transcript() {
        let bridge = AiBridge::new(
            SttClient::new(SttConfig::default()),
            TtsClient::new(TtsConfig::default()),
            SessionConfig::default(),
        );
        let session_id = bridge
            .create_session(Uuid::now_v7(), None)
            .await
            .expect("session");
        let session = bridge.get_session(&session_id).expect("session handle");
        let mut events = session.subscribe();
        session
            .push_audio(&[5_000i16; 160])
            .await
            .expect("push audio");

        let transcript = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::Transcript { text, is_final, .. }) if is_final => {
                        return text;
                    }
                    Ok(_) => continue,
                    Err(_) => return String::new(),
                }
            }
        })
        .await
        .expect("transcript event");
        assert_eq!(transcript, "Mock transcript");
        assert_eq!(
            bridge.get_transcript(&session_id).await.as_deref(),
            Some("Mock transcript")
        );
    }

    #[tokio::test]
    async fn speak_emits_non_silent_tts_audio() {
        let bridge = AiBridge::new(
            SttClient::new(SttConfig::default()),
            TtsClient::new(TtsConfig::default()),
            SessionConfig::default(),
        );
        let session_id = bridge
            .create_session(Uuid::now_v7(), None)
            .await
            .expect("session");
        let session = bridge.get_session(&session_id).expect("session handle");
        let mut events = session.subscribe();
        session.speak("Hello").await.expect("speak");

        let audio = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::TtsAudio { audio, .. }) => return audio,
                    Ok(_) => continue,
                    Err(_) => panic!("session event channel closed"),
                }
            }
        })
        .await
        .expect("tts audio event");
        assert!(!audio.data.is_empty());
        assert!(
            audio.data.iter().any(|&byte| byte != 0),
            "synthetic TTS tone must not be silent"
        );
    }

    #[tokio::test]
    async fn caller_speech_interrupts_tts_playback() {
        let bridge = AiBridge::new(
            SttClient::new(SttConfig::default()),
            TtsClient::new(TtsConfig::default()),
            SessionConfig::default(),
        );
        let session_id = bridge
            .create_session(Uuid::now_v7(), None)
            .await
            .expect("session");
        let session = bridge.get_session(&session_id).expect("session handle");
        let mut events = session.subscribe();
        session.speak("Hello there").await.expect("speak");
        assert!(session.is_speaking());

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::TtsAudio { .. }) => break,
                    Ok(_) => continue,
                    Err(_) => panic!("session event channel closed"),
                }
            }
        })
        .await
        .expect("tts audio event");

        session
            .push_audio(&[5_000i16; 160])
            .await
            .expect("push audio");
        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::TtsInterrupted { session_id: got }) => {
                        assert_eq!(got, session_id);
                        break;
                    }
                    Ok(_) => continue,
                    Err(_) => panic!("session event channel closed"),
                }
            }
        })
        .await
        .expect("barge-in event");
        assert!(!session.is_speaking(), "speaking stops after barge-in");
    }

    #[test]
    fn provider_names_parse_from_config() {
        assert_eq!(SttProvider::parse("custom"), Some(SttProvider::Custom));
        assert_eq!(SttProvider::parse("WHISPER"), Some(SttProvider::Local));
        assert_eq!(SttProvider::parse("nope"), None);
        assert_eq!(TtsProvider::parse("piper"), Some(TtsProvider::Piper));
        assert_eq!(
            TtsProvider::parse("elevenlabs"),
            Some(TtsProvider::ElevenLabs)
        );
        assert_eq!(TtsProvider::parse("nope"), None);
    }
}
