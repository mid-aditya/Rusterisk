//! Offline transcription hook for stored voicemail WAV recordings.

use std::path::Path;

use pbx_ai_bridge::{AudioConfig, AudioFormat, SttClient, SttConfig, SttProvider};
use pbx_media::codec::Resampler;
use pbx_media::playback::AudioClip;

use crate::model::VoicemailError;

/// STT settings derived from the server `[ai]` configuration.
#[derive(Debug, Clone)]
pub struct SttSettings {
    pub provider: String,
    pub api_key: Option<String>,
    pub endpoint: Option<String>,
    pub model: Option<String>,
    pub language: String,
}

impl Default for SttSettings {
    fn default() -> Self {
        Self {
            provider: "local".to_string(),
            api_key: None,
            endpoint: None,
            model: None,
            language: "en-US".to_string(),
        }
    }
}

/// Decode a voicemail WAV (8 kHz or any supported rate), resample to 16 kHz
/// PCM16 and run one-shot STT recognition.
pub async fn transcribe_wav(path: &Path, settings: &SttSettings) -> Result<String, VoicemailError> {
    let bytes = std::fs::read(path)?;
    let clip =
        AudioClip::from_wav(&bytes).map_err(|error| VoicemailError::Audio(error.to_string()))?;
    let mut resampler = Resampler::new(8_000, 16_000);
    let mut pcm16 = Vec::new();
    resampler.process(clip.samples(), &mut pcm16);

    let provider = SttProvider::parse(&settings.provider)
        .ok_or_else(|| VoicemailError::Provider(settings.provider.clone()))?;
    let mut audio = AudioConfig::default();
    audio.input_format = AudioFormat::Pcm16kHz;
    audio.stt_format = AudioFormat::Pcm16kHz;
    audio.vad_enabled = false;
    let client = SttClient::new(SttConfig {
        provider,
        api_key: settings.api_key.clone(),
        endpoint: settings.endpoint.clone(),
        language: settings.language.clone(),
        model: settings.model.clone(),
        sample_rate: 16_000,
        ..SttConfig::default()
    });
    client
        .recognize_once(&pcm16, &audio)
        .await
        .map_err(VoicemailError::Stt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{encode_wav, VoicemailStore};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[tokio::test]
    async fn local_provider_transcribes_stored_voicemail() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rusterisk-voicemail-stt-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("temp dir");
        let store = VoicemailStore::open(&dir).expect("store");
        let message = store
            .save_message_from_wav(
                "1000",
                "alice",
                None,
                &encode_wav(&[100i16; 1600]).expect("wav"),
            )
            .expect("save");
        let path = store.recording_path("1000", message.id);
        let text = transcribe_wav(&path, &SttSettings::default())
            .await
            .expect("transcribe");
        assert_eq!(text, "Mock transcript");

        let invalid = transcribe_wav(
            &path,
            &SttSettings {
                provider: "nonexistent".to_string(),
                ..SttSettings::default()
            },
        )
        .await;
        assert!(matches!(invalid, Err(VoicemailError::Provider(_))));
        let _ = fs::remove_dir_all(dir);
    }
}
