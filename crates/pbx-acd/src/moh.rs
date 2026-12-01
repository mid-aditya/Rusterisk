//! Music on Hold (MoH) streaming for ACD

use dashmap::DashMap;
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
    current_file: std::sync::Mutex<Option<usize>>,
    samples: Arc<std::sync::Mutex<Option<Vec<i16>>>>, // cached audio samples
}

impl MohPlayer {
    pub fn new(config: MohClassConfig) -> Self {
        Self {
            config,
            current_file: std::sync::Mutex::new(None),
            samples: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Get next audio frame (blocking - loads if needed)
    pub fn next_frame(&self, frame_size: usize) -> Vec<i16> {
        match self.config.source {
            MohSource::Builtin => self.generate_tone(frame_size),
            MohSource::Files => self.next_file_frame(frame_size),
            MohSource::Stream(_) => self.generate_silence(frame_size), // Would need streaming impl
            MohSource::LiveInput => self.generate_silence(frame_size), // Would need live input impl
        }
    }

    fn generate_tone(&self, frame_size: usize) -> Vec<i16> {
        // Generate a simple comfort tone (440Hz + 480Hz = US dial tone-ish)
        // For MoH we typically use music, but this is a fallback
        static mut PHASE1: f64 = 0.0;
        static mut PHASE2: f64 = 0.0;
        const SAMPLE_RATE: f64 = 8000.0;
        const FREQ1: f64 = 440.0;
        const FREQ2: f64 = 480.0;

        let mut frame = Vec::with_capacity(frame_size);
        for _ in 0..frame_size {
            unsafe {
                let sample = ((PHASE1.sin() + PHASE2.sin()) * 0.1 * 32767.0) as i16;
                frame.push(sample);
                PHASE1 += 2.0 * std::f64::consts::PI * FREQ1 / SAMPLE_RATE;
                PHASE2 += 2.0 * std::f64::consts::PI * FREQ2 / SAMPLE_RATE;
                if PHASE1 > 2.0 * std::f64::consts::PI {
                    PHASE1 -= 2.0 * std::f64::consts::PI;
                }
                if PHASE2 > 2.0 * std::f64::consts::PI {
                    PHASE2 -= 2.0 * std::f64::consts::PI;
                }
            }
        }
        frame
    }

    fn next_file_frame(&self, frame_size: usize) -> Vec<i16> {
        // Load audio files if not cached
        if self.samples.lock().unwrap().is_none() {
            self.load_audio_files();
        }

        let samples_guard = self.samples.lock().unwrap();
        if let Some(samples) = samples_guard.as_ref() {
            if samples.is_empty() {
                return self.generate_silence(frame_size);
            }

            let mut current_idx = self.current_file.lock().unwrap().unwrap_or(0);
            let mut frame = Vec::with_capacity(frame_size);

            for _ in 0..frame_size {
                frame.push(samples[current_idx]);
                current_idx += 1;
                if current_idx >= samples.len() {
                    if self.config.loop_playback {
                        current_idx = 0;
                        // If random order, pick next random file
                        if self.config.random_order && self.config.files.len() > 1 {
                            // Would need to reload different file
                        }
                    } else {
                        // Pad with silence
                        frame.extend(vec![0; frame_size - frame.len()]);
                        break;
                    }
                }
            }

            *self.current_file.lock().unwrap() = Some(current_idx);
            frame
        } else {
            self.generate_silence(frame_size)
        }
    }

    fn load_audio_files(&self) {
        // This would load and resample audio files to the target sample rate
        // For now, just generate silence as placeholder
        warn!("MoH file loading not fully implemented - using silence");
        *self.samples.lock().unwrap() = Some(vec![]);
    }

    fn generate_silence(&self, frame_size: usize) -> Vec<i16> {
        vec![0; frame_size]
    }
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
}
