//! Music on Hold (MoH) streaming for ACD

use dashmap::DashMap;
use pbx_media::playback::AudioClip;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::cdr::CdrBatch;

/// MoH configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MohConfig {
    pub default_class: String,
    pub classes: HashMap<String, MohClassConfig>,
    pub sample_rate: u32,
    pub channels: u16,
    pub loop_playback: bool,
}

impl Default for MohConfig {
    fn default() -> Self {
        let mut classes = HashMap::new();
        classes.insert(
            "default".to_string(),
            MohClassConfig {
                name: "default".to_string(),
                source: MohSource::Builtin,
                files: vec![],
                directory: None,
                random_order: false,
                volume: 1.0,
                loop_playback: true,
            },
        );

        Self {
            default_class: "default".to_string(),
            classes,
            sample_rate: 8000,
            channels: 1,
            loop_playback: true,
        }
    }
}

/// MoH class configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MohClassConfig {
    pub name: String,
    pub source: MohSource,
    pub files: Vec<PathBuf>,
    pub directory: Option<PathBuf>,
    pub random_order: bool,
    pub volume: f32,
    pub loop_playback: bool,
}

/// MoH audio source
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum MohSource {
    /// Built-in tone/generated audio
    Builtin,
    /// Audio files from directory
    Files,
    /// External stream (URL)
    Stream(String),
    /// Live input (e.g., radio)
    LiveInput,
}

/// MoH player for a specific class
pub struct MohPlayer {
    config: MohClassConfig,
    state: std::sync::Mutex<MohState>,
}

#[derive(Default)]
struct MohState {
    clips: Option<Vec<Vec<i16>>>,
    clip_index: usize,
    position: usize,
    phase1: f64,
    phase2: f64,
}

impl MohPlayer {
    pub fn new(config: MohClassConfig) -> Self {
        Self {
            config,
            state: std::sync::Mutex::new(MohState::default()),
        }
    }

    /// Get the next audio frame (loads WAV files on first use).
    pub fn next_frame(&self, frame_size: usize) -> Vec<i16> {
        let mut state = self.state.lock().expect("MoH state lock");
        match self.config.source {
            MohSource::Builtin => tone_frame(&mut state, frame_size),
            MohSource::Files => self.file_frame(&mut state, frame_size),
            MohSource::Stream(_) | MohSource::LiveInput => vec![0; frame_size],
        }
    }

    pub fn reset(&self) {
        let mut state = self.state.lock().expect("MoH state lock");
        state.clip_index = 0;
        state.position = 0;
    }

    fn file_frame(&self, state: &mut MohState, frame_size: usize) -> Vec<i16> {
        if state.clips.is_none() {
            state.clips = Some(self.load_clips());
        }
        let Some(clips) = state.clips.as_ref() else {
            return vec![0; frame_size];
        };
        if clips.is_empty() || frame_size == 0 {
            return vec![0; frame_size];
        }
        let mut frame = Vec::with_capacity(frame_size);
        while frame.len() < frame_size {
            let clip = &clips[state.clip_index.min(clips.len() - 1)];
            if state.position >= clip.len() {
                state.clip_index += 1;
                state.position = 0;
                if state.clip_index >= clips.len() {
                    if self.config.loop_playback {
                        state.clip_index = 0;
                    } else {
                        break;
                    }
                }
                continue;
            }
            let take = (clip.len() - state.position).min(frame_size - frame.len());
            frame.extend_from_slice(&clip[state.position..state.position + take]);
            state.position += take;
        }
        frame.resize(frame_size, 0);
        frame
    }

    fn load_clips(&self) -> Vec<Vec<i16>> {
        let mut paths = self.config.files.clone();
        if let Some(directory) = &self.config.directory {
            if let Ok(entries) = std::fs::read_dir(directory) {
                let mut discovered: Vec<PathBuf> = entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.extension()
                            .and_then(|extension| extension.to_str())
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("wav"))
                    })
                    .collect();
                discovered.sort();
                paths.extend(discovered);
            }
        }
        let mut clips = Vec::new();
        for path in paths {
            match std::fs::read(&path) {
                Ok(bytes) => match AudioClip::from_wav(&bytes) {
                    Ok(clip) => clips.push(clip.samples().to_vec()),
                    Err(error) => {
                        warn!(path = %path.display(), %error, "MoH clip decode failed");
                    }
                },
                Err(error) => {
                    warn!(path = %path.display(), %error, "MoH clip read failed");
                }
            }
        }
        if clips.is_empty() {
            warn!("MoH has no playable WAV clips; holding silence");
        }
        clips
    }
}

fn tone_frame(state: &mut MohState, frame_size: usize) -> Vec<i16> {
    const SAMPLE_RATE: f64 = 8000.0;
    const FREQ1: f64 = 440.0;
    const FREQ2: f64 = 480.0;
    let mut frame = Vec::with_capacity(frame_size);
    for _ in 0..frame_size {
        let sample = ((state.phase1.sin() + state.phase2.sin()) * 0.1 * 32767.0) as i16;
        frame.push(sample);
        state.phase1 += 2.0 * std::f64::consts::PI * FREQ1 / SAMPLE_RATE;
        state.phase2 += 2.0 * std::f64::consts::PI * FREQ2 / SAMPLE_RATE;
        if state.phase1 > 2.0 * std::f64::consts::PI {
            state.phase1 -= 2.0 * std::f64::consts::PI;
        }
        if state.phase2 > 2.0 * std::f64::consts::PI {
            state.phase2 -= 2.0 * std::f64::consts::PI;
        }
    }
    frame
}

/// Music on Hold manager
pub struct MusicOnHold {
    config: MohConfig,
    players: DashMap<String, Arc<MohPlayer>>,
    cdr_batch: Option<CdrBatch>,
}

impl MusicOnHold {
    pub fn new(config: MohConfig) -> Self {
        let mut moh = Self {
            config,
            players: DashMap::new(),
            cdr_batch: None,
        };
        moh.init_players();
        moh
    }

    fn init_players(&mut self) {
        for (name, class_config) in &self.config.classes {
            let player = Arc::new(MohPlayer::new(class_config.clone()));
            self.players.insert(name.clone(), player);
        }
    }

    pub fn set_cdr_batch(&mut self, cdr_batch: CdrBatch) {
        self.cdr_batch = Some(cdr_batch);
    }

    /// Get a MoH player for a class
    pub fn get_player(&self, class: &str) -> Option<Arc<MohPlayer>> {
        self.players.get(class).map(|p| p.clone()).or_else(|| {
            self.players
                .get(&self.config.default_class)
                .map(|p| p.clone())
        })
    }

    /// Generate MoH audio for a call (returns samples)
    pub fn generate_audio(&self, class: &str, frame_size: usize, sample_rate: u32) -> Vec<i16> {
        if let Some(player) = self.get_player(class) {
            // Resample if needed (simplified)
            let mut frame = player.next_frame(frame_size);
            if sample_rate != self.config.sample_rate {
                // Simple resampling would go here
                // For now, just return as-is
            }
            // Apply volume
            let volume = self
                .config
                .classes
                .get(class)
                .map(|c| c.volume)
                .unwrap_or(1.0);
            if volume != 1.0 {
                for sample in &mut frame {
                    *sample = (*sample as f32 * volume) as i16;
                }
            }
            frame
        } else {
            vec![0; frame_size]
        }
    }

    /// Add a new MoH class
    pub fn add_class(&self, config: MohClassConfig) {
        let player = Arc::new(MohPlayer::new(config.clone()));
        self.players.insert(config.name.clone(), player);
    }

    /// Remove a MoH class
    pub fn remove_class(&self, name: &str) -> bool {
        if name == self.config.default_class {
            warn!("Cannot remove default MoH class");
            return false;
        }
        self.players.remove(name).is_some()
    }

    /// List available MoH classes
    pub fn list_classes(&self) -> Vec<String> {
        self.players.iter().map(|p| p.key().clone()).collect()
    }

    pub fn config(&self) -> &MohConfig {
        &self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_moh_creation() {
        let config = MohConfig::default();
        let moh = MusicOnHold::new(config);

        let frame = moh.generate_audio("default", 160, 8000); // 20ms at 8kHz
        assert_eq!(frame.len(), 160);
    }

    #[test]
    fn test_moh_builtin_tone() {
        let config = MohConfig::default();
        let moh = MusicOnHold::new(config);

        let frame1 = moh.generate_audio("default", 160, 8000);
        let frame2 = moh.generate_audio("default", 160, 8000);

        // Tone should be different (continuously generated)
        assert_ne!(frame1, frame2);
    }

    fn write_wav(path: &std::path::Path, samples: &[i16]) {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("wav writer");
        for &sample in samples {
            writer.write_sample(sample).expect("sample");
        }
        writer.finalize().expect("finalize");
    }

    #[test]
    fn plays_wav_files_and_loops() {
        let path = std::env::temp_dir().join(format!("rusterisk-moh-{}.wav", Uuid::new_v4()));
        let samples: Vec<i16> = (0..400)
            .map(|index| ((index as f32 * 0.3).sin() * 8_000.0) as i16)
            .collect();
        write_wav(&path, &samples);

        let mut classes = HashMap::new();
        classes.insert(
            "music".to_string(),
            MohClassConfig {
                name: "music".to_string(),
                source: MohSource::Files,
                files: vec![path.clone()],
                directory: None,
                random_order: false,
                volume: 1.0,
                loop_playback: true,
            },
        );
        let moh = MusicOnHold::new(MohConfig {
            default_class: "music".to_string(),
            classes,
            sample_rate: 8_000,
            channels: 1,
            loop_playback: true,
        });
        for _ in 0..6 {
            let frame = moh.generate_audio("music", 160, 8_000);
            assert_eq!(frame.len(), 160);
            assert!(
                frame.iter().any(|&sample| sample != 0),
                "expected audio from the WAV clip"
            );
        }
        let _ = std::fs::remove_file(path);
    }
}
