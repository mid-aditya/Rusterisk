//! Offline transcription of recorded WAV files into stored transcripts.

use std::path::Path;
use std::time::SystemTime;

use pbx_acd::{call_uuid, Store, TranscriptRecord};
use pbx_ai_bridge::{AudioConfig, AudioFormat, SttClient, SttConfig, SttProvider};
use pbx_media::codec::Resampler;
use pbx_media::playback::AudioClip;
use thiserror::Error;
use uuid::Uuid;

use crate::config::Config;

#[derive(Debug, Error)]
pub enum TranscribeError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("audio error: {0}")]
    Audio(String),
    #[error("unknown ai.stt_provider: {0}")]
    Provider(String),
    #[error("stt error: {0}")]
    Stt(String),
    #[error("storage error: {0}")]
    Storage(#[from] pbx_acd::StoreError),
    #[error("field crypto error: {0}")]
    Crypto(String),
}

#[derive(Debug, Clone)]
pub struct OfflineTranscript {
    pub text: String,
    pub call_id: Uuid,
    pub persisted: bool,
    pub transcript_id: Option<Uuid>,
}

pub async fn transcribe_file(
    config: &Config,
    path: &Path,
    call_ref: Option<&str>,
) -> Result<OfflineTranscript, TranscribeError> {
    let bytes = std::fs::read(path)?;
    let clip =
        AudioClip::from_wav(&bytes).map_err(|error| TranscribeError::Audio(error.to_string()))?;
    let mut resampler = Resampler::new(8_000, 16_000);
    let mut pcm16 = Vec::new();
    resampler.process(clip.samples(), &mut pcm16);

    let provider = SttProvider::parse(&config.ai.stt_provider)
        .ok_or_else(|| TranscribeError::Provider(config.ai.stt_provider.clone()))?;
    let mut audio = AudioConfig::default();
    audio.input_format = AudioFormat::Pcm16kHz;
    audio.stt_format = AudioFormat::Pcm16kHz;
    audio.vad_enabled = false;
    let client = SttClient::new(SttConfig {
        provider,
        api_key: config.ai.stt_api_key.clone(),
        endpoint: config.ai.stt_endpoint.clone(),
        language: config.ai.language.clone(),
        model: config.ai.stt_model.clone(),
        sample_rate: 16_000,
        ..SttConfig::default()
    });
    let text = client
        .recognize_once(&pcm16, &audio)
        .await
        .map_err(TranscribeError::Stt)?;

    let derived_ref = call_ref.map(str::to_string).unwrap_or_else(|| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| "offline".to_string())
    });
    let call_id = call_uuid(&derived_ref);

    let mut persisted = false;
    let mut transcript_id = None;
    if let Some(url) = &config.storage.url {
        let cipher = config
            .field_cipher()
            .map_err(|error| TranscribeError::Crypto(error.to_string()))?;
        let store = Store::connect(url).await?.with_cipher(cipher);
        store.migrate().await?;
        let record = TranscriptRecord {
            id: Uuid::new_v4(),
            call_id,
            session_id: None,
            source: "offline".to_string(),
            source_path: Some(path.display().to_string()),
            text: text.clone(),
            is_final: true,
            confidence: 0.95,
            created_at: SystemTime::now(),
        };
        store.save_transcript(&record).await?;
        store.close().await;
        transcript_id = Some(record.id);
        persisted = true;
    }

    Ok(OfflineTranscript {
        text,
        call_id,
        persisted,
        transcript_id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("rusterisk-{tag}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn write_wav(path: &Path) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("wav writer");
        for index in 0..320 {
            writer
                .write_sample(((index as f32 * 0.2).sin() * 4_000.0) as i16)
                .expect("sample");
        }
        writer.finalize().expect("finalize wav");
    }

    #[tokio::test]
    async fn transcribes_wav_offline_and_persists_transcript() {
        let root = temp_dir("transcribe");
        let wav = root.join("call-offline.wav");
        write_wav(&wav);
        let mut config = Config::default();
        config.storage.url = Some(format!("sqlite://{}", root.join("pbx.db").display()));
        config.ai.enabled = true;
        config.ai.stt_provider = "local".to_string();
        config.security.field_encryption_key = Some("offline-field-key".to_string());

        let result = transcribe_file(&config, &wav, Some("call-offline"))
            .await
            .expect("offline transcription");
        assert_eq!(result.text, "Mock transcript");
        assert!(result.persisted);
        assert!(result.transcript_id.is_some());
        assert_eq!(result.call_id, call_uuid("call-offline"));

        let cipher = config.field_cipher().expect("field cipher");
        let store = Store::connect(config.storage.url.as_deref().expect("url"))
            .await
            .expect("connect store")
            .with_cipher(cipher);
        assert!(store.encrypted());
        let rows = store
            .transcripts_for_call_ref("call-offline")
            .await
            .expect("transcripts");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "Mock transcript");
        assert_eq!(rows[0].source, "offline");
        assert!(rows[0].is_final);
        assert!(rows[0].session_id.is_none());
        assert!(rows[0]
            .source_path
            .as_deref()
            .is_some_and(|path| path.ends_with("call-offline.wav")));
        store.close().await;

        let raw_store = Store::connect(config.storage.url.as_deref().expect("url"))
            .await
            .expect("connect raw store");
        let raw_rows = raw_store
            .transcripts_for_call_ref("call-offline")
            .await
            .expect("raw transcripts");
        assert!(raw_rows[0].text.starts_with("enc:v1:"));
        raw_store.close().await;
        let _ = fs::remove_dir_all(root);
    }
}
