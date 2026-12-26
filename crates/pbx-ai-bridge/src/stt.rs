//! Speech-to-Text (STT) client implementations

use async_trait::async_trait;
use bytes::Bytes;
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::audio::{AudioConfig, AudioFormat, AudioFrame};

/// STT provider types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttProvider {
    /// Google Cloud Speech-to-Text
    Google,
    /// AWS Transcribe
    AWS,
    /// Azure Speech Services
    Azure,
    /// Deepgram
    Deepgram,
    /// AssemblyAI
    AssemblyAI,
    /// Local (Whisper, Vosk, etc.)
    Local,
    /// Custom WebSocket endpoint
    Custom,
}

impl SttProvider {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "google" => Some(SttProvider::Google),
            "aws" | "transcribe" => Some(SttProvider::AWS),
            "azure" => Some(SttProvider::Azure),
            "deepgram" => Some(SttProvider::Deepgram),
            "assemblyai" | "assembly_ai" | "assembly-ai" => Some(SttProvider::AssemblyAI),
            "local" | "whisper" | "vosk" => Some(SttProvider::Local),
            "custom" => Some(SttProvider::Custom),
            _ => None,
        }
    }
}

/// STT configuration
#[derive(Debug, Clone)]
pub struct SttConfig {
    pub provider: SttProvider,
    pub api_key: Option<String>,
    pub endpoint: Option<String>,
    pub language: String,
    pub model: Option<String>,
    pub sample_rate: u32,
    pub interim_results: bool,
    pub punctuation: bool,
    pub profanity_filter: bool,
    pub speaker_diarization: bool,
    pub max_alternatives: u32,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            provider: SttProvider::Local,
            api_key: None,
            endpoint: None,
            language: "en-US".to_string(),
            model: None,
            sample_rate: 16000,
            interim_results: true,
            punctuation: true,
            profanity_filter: false,
            speaker_diarization: false,
            max_alternatives: 1,
        }
    }
}

/// STT events
#[derive(Debug, Clone)]
pub enum SttEvent {
    /// Transcript received (interim or final)
    Transcript {
        text: String,
        is_final: bool,
        confidence: f32,
        alternatives: Vec<SttAlternative>,
    },
    /// End of utterance detected
    EndOfUtterance,
    /// Speech started
    SpeechStarted,
    /// Error
    Error(String),
}

/// Alternative transcript
#[derive(Debug, Clone)]
pub struct SttAlternative {
    pub transcript: String,
    pub confidence: f32,
}

/// STT streaming handle
pub struct SttStream {
    event_tx: mpsc::UnboundedSender<SttEvent>,
    event_rx: mpsc::UnboundedReceiver<SttEvent>,
    audio_tx: mpsc::UnboundedSender<AudioFrame>,
    _handle: tokio::task::JoinHandle<()>,
}

impl SttStream {
    pub async fn send_audio(&mut self, frame: AudioFrame) -> Result<(), String> {
        self.audio_tx
            .send(frame)
            .map_err(|_| "STT stream closed".to_string())
    }

    pub fn sender(&self) -> mpsc::UnboundedSender<AudioFrame> {
        self.audio_tx.clone()
    }

    pub async fn next(&mut self) -> Option<Result<SttEvent, String>> {
        self.event_rx.recv().await.map(Ok)
    }

    pub async fn close(mut self) -> Result<(), String> {
        self.audio_tx.closed().await;
        Ok(())
    }
}

/// STT client trait for different providers
#[async_trait]
pub trait SttClientTrait: Send + Sync {
    async fn start_stream(&self, config: &AudioConfig) -> Result<SttStream, String>;
    async fn stop_stream(&self) -> Result<(), String>;
    async fn recognize_once(&self, audio: &[i16], config: &AudioConfig) -> Result<String, String>;
}

/// Main STT client
pub struct SttClient {
    provider: SttProvider,
    config: SttConfig,
    inner: Arc<dyn SttClientTrait>,
}

impl SttClient {
    pub fn new(config: SttConfig) -> Self {
        let provider = config.provider;
        let inner: Arc<dyn SttClientTrait> = match provider {
            SttProvider::Google => Arc::new(GoogleSttClient::new(config.clone())),
            SttProvider::AWS => Arc::new(AwsTranscribeClient::new(config.clone())),
            SttProvider::Azure => Arc::new(AzureSpeechClient::new(config.clone())),
            SttProvider::Deepgram => Arc::new(DeepgramClient::new(config.clone())),
            SttProvider::AssemblyAI => Arc::new(AssemblyAIClient::new(config.clone())),
            SttProvider::Local => Arc::new(LocalWhisperClient::new(config.clone())),
            SttProvider::Custom => Arc::new(CustomSttClient::new(config.clone())),
        };

        Self {
            provider,
            config,
            inner,
        }
    }

    pub fn provider(&self) -> SttProvider {
        self.provider
    }

    pub fn config(&self) -> &SttConfig {
        &self.config
    }

    pub async fn start_stream(&self, audio_config: &AudioConfig) -> Result<SttStream, String> {
        self.inner.start_stream(audio_config).await
    }

    pub async fn stop_stream(&self) -> Result<(), String> {
        self.inner.stop_stream().await
    }

    pub async fn recognize_once(
        &self,
        audio: &[i16],
        audio_config: &AudioConfig,
    ) -> Result<String, String> {
        self.inner.recognize_once(audio, audio_config).await
    }
}

// Provider implementations (stubs for now)

struct GoogleSttClient {
    config: SttConfig,
}

impl GoogleSttClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for GoogleSttClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("Google STT not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

struct AwsTranscribeClient {
    config: SttConfig,
}

impl AwsTranscribeClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for AwsTranscribeClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("AWS Transcribe not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

struct AzureSpeechClient {
    config: SttConfig,
}

impl AzureSpeechClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for AzureSpeechClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("Azure Speech not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

struct DeepgramClient {
    config: SttConfig,
}

impl DeepgramClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for DeepgramClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("Deepgram not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

struct AssemblyAIClient {
    config: SttConfig,
}

impl AssemblyAIClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for AssemblyAIClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("AssemblyAI not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

struct LocalWhisperClient {
    config: SttConfig,
}

impl LocalWhisperClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for LocalWhisperClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("Local Whisper not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        // Could use whisper.cpp or similar here
        Ok("Mock transcript".to_string())
    }
}

struct CustomSttClient {
    config: SttConfig,
}

impl CustomSttClient {
    fn new(config: SttConfig) -> Self {
        Self { config }
    }
}

#[async_trait]
impl SttClientTrait for CustomSttClient {
    async fn start_stream(&self, _config: &AudioConfig) -> Result<SttStream, String> {
        warn!("Custom STT not fully implemented - returning mock stream");
        Ok(create_mock_stream())
    }

    async fn stop_stream(&self) -> Result<(), String> {
        Ok(())
    }

    async fn recognize_once(
        &self,
        _audio: &[i16],
        _config: &AudioConfig,
    ) -> Result<String, String> {
        Ok("Mock transcript".to_string())
    }
}

/// Create a mock STT stream for testing
fn create_mock_stream() -> SttStream {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
    let event_tx_clone = event_tx.clone();

    let handle = tokio::spawn(async move {
        while let Some(_frame) = audio_rx.recv().await {
            // Simulate STT processing
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

            let _ = event_tx_clone.send(SttEvent::Transcript {
                text: "Mock transcript".to_string(),
                is_final: true,
                confidence: 0.95,
                alternatives: vec![],
            });
        }
    });

    SttStream {
        event_tx,
        event_rx,
        audio_tx,
        _handle: handle,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_stt_config_default() {
        let config = SttConfig::default();
        assert_eq!(config.provider, SttProvider::Local);
        assert_eq!(config.language, "en-US");
        assert_eq!(config.sample_rate, 16000);
    }

    #[tokio::test]
    async fn test_stt_client_creation() {
        let config = SttConfig::default();
        let client = SttClient::new(config);
        assert_eq!(client.provider(), SttProvider::Local);
    }

    #[tokio::test]
    async fn recognize_once_returns_mock_transcript() {
        let client = SttClient::new(SttConfig::default());
        let text = client
            .recognize_once(&[0i16; 160], &AudioConfig::default())
            .await
            .expect("offline recognition");
        assert_eq!(text, "Mock transcript");
    }
}
