//! AI Bridge session management

use bytes::Bytes;
use dashmap::DashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, Mutex};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::audio::{AudioConfig, AudioFormat, AudioFrame, PcmConverter};
use crate::stt::{SttClient, SttEvent};
use crate::tts::{TtsClient, TtsEvent};

/// Unique session identifier
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SessionId(Uuid);

impl SessionId {
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    pub fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }

    pub fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl Default for SessionId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Session configuration
#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub audio: AudioConfig,
    pub stt_enabled: bool,
    pub tts_enabled: bool,
    pub interim_results: bool,
    pub language: String,
    pub stt_model: Option<String>,
    pub tts_voice: Option<String>,
    pub max_session_duration: Duration,
    pub silence_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            audio: AudioConfig::default(),
            stt_enabled: true,
            tts_enabled: true,
            interim_results: true,
            language: "en-US".to_string(),
            stt_model: None,
            tts_voice: None,
            max_session_duration: Duration::from_secs(3600), // 1 hour
            silence_timeout: Duration::from_secs(30),
        }
    }
}

/// Session events
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// Session started
    Started {
        session_id: SessionId,
        call_id: Uuid,
    },
    /// Audio received from call
    AudioReceived {
        session_id: SessionId,
        frame: AudioFrame,
    },
    /// STT transcript (interim or final)
    Transcript {
        session_id: SessionId,
        text: String,
        is_final: bool,
        confidence: f32,
    },
    /// TTS audio generated
    TtsAudio {
        session_id: SessionId,
        audio: AudioFrame,
    },
    /// Caller speech interrupted ongoing TTS playback (barge-in)
    TtsInterrupted { session_id: SessionId },
    /// Session ended
    Ended {
        session_id: SessionId,
        reason: String,
    },
    /// Error occurred
    Error {
        session_id: SessionId,
        error: String,
    },
}

/// AI Bridge session for a single call
pub struct AiBridgeSession {
    id: SessionId,
    call_id: Uuid,
    config: SessionConfig,
    stt_client: Arc<SttClient>,
    tts_client: Arc<TtsClient>,
    converter: Mutex<PcmConverter>,
    event_tx: broadcast::Sender<SessionEvent>,
    stt_audio_tx: Mutex<Option<mpsc::UnboundedSender<AudioFrame>>>,
    transcript_buffer: Arc<Mutex<String>>,
    final_transcript: Arc<Mutex<String>>,
    is_active: Arc<std::sync::atomic::AtomicBool>,
    last_audio_time: Arc<Mutex<Instant>>,
    silence_detected: Arc<std::sync::atomic::AtomicBool>,
    speaking: Arc<std::sync::atomic::AtomicBool>,
    tts_generation: Arc<std::sync::atomic::AtomicU64>,
    vad: Mutex<crate::audio::Vad>,
}

impl AiBridgeSession {
    pub async fn new(
        id: SessionId,
        call_id: Uuid,
        config: SessionConfig,
        stt_client: Arc<SttClient>,
        tts_client: Arc<TtsClient>,
    ) -> Result<Self, crate::AiBridgeError> {
        let (event_tx, _) = broadcast::channel(128);
        let converter = Mutex::new(PcmConverter::new(config.audio.clone()));
        let vad = Mutex::new(crate::audio::Vad::new(
            100.0,
            config.audio.frame_size_samples(config.audio.input_format),
        ));

        let session = Self {
            id,
            call_id,
            config,
            stt_client,
            tts_client,
            converter,
            event_tx,
            stt_audio_tx: Mutex::new(None),
            transcript_buffer: Arc::new(Mutex::new(String::new())),
            final_transcript: Arc::new(Mutex::new(String::new())),
            is_active: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            last_audio_time: Arc::new(Mutex::new(Instant::now())),
            silence_detected: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            speaking: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tts_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            vad,
        };

        // Start STT streaming if enabled
        if session.config.stt_enabled {
            session.start_stt().await?;
        }

        // Start silence detection task
        session.start_silence_detection();

        info!(session_id = %id, call_id = %call_id, "AI Bridge session created");
        let _ = session.event_tx.send(SessionEvent::Started {
            session_id: id,
            call_id,
        });

        Ok(session)
    }

    pub fn id(&self) -> SessionId {
        self.id
    }

    pub fn call_id(&self) -> Uuid {
        self.call_id
    }

    pub fn config(&self) -> &SessionConfig {
        &self.config
    }

    pub fn is_active(&self) -> bool {
        self.is_active.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn is_speaking(&self) -> bool {
        self.speaking.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Subscribe to session events (transcripts, TTS audio, errors).
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.event_tx.subscribe()
    }

    /// Push audio from call to STT
    pub async fn push_audio(&self, audio: &[i16]) -> Result<(), crate::AiBridgeError> {
        if !self.is_active() {
            return Err(crate::AiBridgeError::SessionNotFound);
        }

        // Update last audio time
        *self.last_audio_time.lock().await = Instant::now();
        self.silence_detected
            .store(false, std::sync::atomic::Ordering::Relaxed);

        // Convert to STT format if needed
        let stt_audio = {
            let mut converter = self.converter.lock().await;
            converter.to_stt_format(audio)
        };

        // Run VAD
        let is_speech = {
            let mut vad = self.vad.lock().await;
            vad.process(&stt_audio)
        };
        if is_speech
            && self
                .speaking
                .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            let _ = self.event_tx.send(SessionEvent::TtsInterrupted {
                session_id: self.id,
            });
        }

        // Send to STT if speech detected or always send for continuous
        if is_speech || !self.config.audio.vad_enabled {
            // Convert to bytes for STT client
            let audio_bytes: Vec<u8> = stt_audio.iter().flat_map(|s| s.to_le_bytes()).collect();

            let frame = AudioFrame::new(Bytes::from(audio_bytes), self.config.audio.stt_format);

            let _ = self.event_tx.send(SessionEvent::AudioReceived {
                session_id: self.id,
                frame: frame.clone(),
            });
            if let Some(sender) = self.stt_audio_tx.lock().await.as_ref() {
                let _ = sender.send(frame);
            }
        }

        Ok(())
    }

    /// Get current transcript (interim + final)
    pub async fn get_transcript(&self) -> Option<String> {
        let interim = self.transcript_buffer.lock().await.clone();
        let final_tx = self.final_transcript.lock().await.clone();

        if interim.is_empty() && final_tx.is_empty() {
            return None;
        }

        Some(format!("{} {}", final_tx, interim).trim().to_string())
    }

    /// Get final transcript only
    pub async fn get_final_transcript(&self) -> String {
        self.final_transcript.lock().await.clone()
    }

    /// Speak text via TTS
    pub async fn speak(&self, text: &str) -> Result<(), crate::AiBridgeError> {
        if !self.config.tts_enabled {
            return Err(crate::AiBridgeError::Tts("TTS not enabled".to_string()));
        }

        let audio = self
            .tts_client
            .synthesize(text, &self.config)
            .await
            .map_err(|e| crate::AiBridgeError::Tts(e.to_string()))?;

        // Convert from TTS format to output format
        let output_audio = {
            let mut converter = self.converter.lock().await;
            converter.from_tts_format(&audio)
        };

        // Create output frame
        let audio_bytes: Vec<u8> = output_audio.iter().flat_map(|s| s.to_le_bytes()).collect();

        let frame = AudioFrame::new(
            bytes::Bytes::from(audio_bytes),
            self.config.audio.output_format,
        );
        let duration_ms = (output_audio.len() as u64 * 1_000
            / self.config.audio.output_format.sample_rate().max(1) as u64)
            .max(1);
        self.speaking
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let generation = self
            .tts_generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let speaking = self.speaking.clone();
        let tts_generation = self.tts_generation.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(duration_ms + 50)).await;
            if tts_generation.load(std::sync::atomic::Ordering::Relaxed) == generation {
                speaking.store(false, std::sync::atomic::Ordering::Relaxed);
            }
        });

        // Emit TTS audio event (to be played to call)
        let _ = self.event_tx.send(SessionEvent::TtsAudio {
            session_id: self.id,
            audio: frame,
        });

        Ok(())
    }

    /// Start STT streaming
    async fn start_stt(&self) -> Result<(), crate::AiBridgeError> {
        let mut stream = self
            .stt_client
            .start_stream(&self.config.audio)
            .await
            .map_err(crate::AiBridgeError::Stt)?;
        *self.stt_audio_tx.lock().await = Some(stream.sender());

        let session_id = self.id;
        let transcript_buffer = self.transcript_buffer.clone();
        let final_transcript = self.final_transcript.clone();
        let event_tx = self.event_tx.clone();
        let is_active = self.is_active.clone();

        tokio::spawn(async move {
            while is_active.load(std::sync::atomic::Ordering::Relaxed) {
                match stream.next().await {
                    Some(Ok(SttEvent::Transcript {
                        text,
                        is_final,
                        confidence,
                        alternatives: _,
                    })) => {
                        if is_final {
                            let mut final_tx = final_transcript.lock().await;
                            if !final_tx.is_empty() {
                                final_tx.push(' ');
                            }
                            final_tx.push_str(&text);

                            // Clear interim buffer
                            *transcript_buffer.lock().await = String::new();
                        } else {
                            *transcript_buffer.lock().await = text.clone();
                        }

                        let _ = event_tx.send(SessionEvent::Transcript {
                            session_id,
                            text,
                            is_final,
                            confidence,
                        });
                    }
                    Some(Ok(SttEvent::EndOfUtterance)) => {
                        debug!(session_id = %session_id, "End of utterance");
                    }
                    Some(Ok(SttEvent::SpeechStarted)) => {
                        debug!(session_id = %session_id, "Speech started");
                    }
                    Some(Ok(SttEvent::Error(e))) => {
                        warn!(session_id = %session_id, error = %e, "STT error");
                        let _ = event_tx.send(SessionEvent::Error {
                            session_id,
                            error: format!("STT error: {}", e),
                        });
                        break;
                    }
                    Some(Err(e)) => {
                        warn!(session_id = %session_id, error = %e, "STT error");
                        let _ = event_tx.send(SessionEvent::Error {
                            session_id,
                            error: format!("STT error: {}", e),
                        });
                        break;
                    }
                    None => break,
                }
            }
        });

        Ok(())
    }

    /// Start silence detection task
    fn start_silence_detection(&self) {
        let last_audio_time = self.last_audio_time.clone();
        let silence_detected = self.silence_detected.clone();
        let is_active = self.is_active.clone();
        let silence_timeout = self.config.silence_timeout;
        let event_tx = self.event_tx.clone();
        let session_id = self.id;

        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(1));
            while is_active.load(std::sync::atomic::Ordering::Relaxed) {
                interval.tick().await;

                let last_time = *last_audio_time.lock().await;
                if last_time.elapsed() > silence_timeout {
                    if !silence_detected.load(std::sync::atomic::Ordering::Relaxed) {
                        silence_detected.store(true, std::sync::atomic::Ordering::Relaxed);
                        warn!(session_id = %session_id, "Silence timeout reached");
                        let _ = event_tx.send(SessionEvent::Error {
                            session_id,
                            error: "Silence timeout".to_string(),
                        });
                    }
                }
            }
        });
    }

    /// End the session
    pub async fn end(&self, reason: String) {
        if self
            .is_active
            .swap(false, std::sync::atomic::Ordering::Relaxed)
        {
            self.speaking
                .store(false, std::sync::atomic::Ordering::Relaxed);
            self.tts_generation
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            info!(session_id = %self.id, reason = %reason, "AI Bridge session ended");

            let _ = self.event_tx.send(SessionEvent::Ended {
                session_id: self.id,
                reason,
            });

            // Stop STT stream
            *self.stt_audio_tx.lock().await = None;
            if self.config.stt_enabled {
                let _ = self.stt_client.stop_stream().await;
            }
        }
    }
}

impl Drop for AiBridgeSession {
    fn drop(&mut self) {
        // Session cleanup happens in end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::AudioConfig;

    #[test]
    fn test_session_id() {
        let id1 = SessionId::new();
        let id2 = SessionId::new();
        assert_ne!(id1, id2);
    }

    #[test]
    fn test_session_config_default() {
        let config = SessionConfig::default();
        assert!(config.stt_enabled);
        assert!(config.tts_enabled);
        assert_eq!(config.language, "en-US");
    }
}
