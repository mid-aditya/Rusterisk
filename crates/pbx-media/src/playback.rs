//! IVR playback: WAV loading, playlists and paced 20 ms frame sources.
//!
//! Clips are normalised to mono 8 kHz PCM so the relay can encode them into
//! whichever codec a leg negotiated. A looped playlist doubles as a music-on-
//! hold source.

use std::io::Cursor;
use std::sync::Arc;

use thiserror::Error;

use crate::codec::Resampler;

/// Frame length used for playback pacing (20 ms at 8 kHz).
pub const FRAME_SAMPLES: usize = 160;
/// Playback pacing interval in milliseconds.
pub const FRAME_MS: u32 = 20;
const TARGET_SAMPLE_RATE: u32 = 8_000;

#[derive(Debug, Error)]
pub enum PlaybackError {
    #[error("invalid WAV audio: {0}")]
    Wav(String),
    #[error("WAV file has no audio samples")]
    Empty,
}

/// Mono 8 kHz PCM audio ready for encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioClip {
    samples: Vec<i16>,
}

impl AudioClip {
    /// Decode a WAV file (8/16/24/32-bit integer or 32-bit float) to mono 8 kHz.
    pub fn from_wav(bytes: &[u8]) -> Result<Self, PlaybackError> {
        let mut reader = hound::WavReader::new(Cursor::new(bytes))
            .map_err(|error| PlaybackError::Wav(error.to_string()))?;
        let spec = reader.spec();
        let mono = match spec.sample_format {
            hound::SampleFormat::Float => {
                let samples: Result<Vec<f32>, _> = reader.samples::<f32>().collect();
                let samples = samples.map_err(|error| PlaybackError::Wav(error.to_string()))?;
                downmix(&samples, spec.channels, |value| {
                    (value * i16::MAX as f32) as i16
                })
            }
            hound::SampleFormat::Int => {
                let samples: Result<Vec<i32>, _> = reader.samples::<i32>().collect();
                let samples = samples.map_err(|error| PlaybackError::Wav(error.to_string()))?;
                let bits = spec.bits_per_sample;
                downmix(&samples, spec.channels, |value| scale_int(value, bits))
            }
        };
        if mono.is_empty() {
            return Err(PlaybackError::Empty);
        }
        Ok(Self::from_pcm(mono, spec.sample_rate))
    }

    /// Build a clip from mono PCM, resampling to 8 kHz.
    pub fn from_pcm(samples: Vec<i16>, sample_rate: u32) -> Self {
        if sample_rate == TARGET_SAMPLE_RATE {
            return Self { samples };
        }
        let mut resampler = Resampler::new(sample_rate, TARGET_SAMPLE_RATE);
        let mut resampled = Vec::new();
        resampler.process(&samples, &mut resampled);
        Self { samples: resampled }
    }

    pub fn with_gain(mut self, gain: f32) -> Self {
        if (gain - 1.0).abs() > f32::EPSILON {
            for sample in &mut self.samples {
                *sample = (*sample as f32 * gain).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            }
        }
        self
    }

    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    pub fn duration_ms(&self) -> u32 {
        (self.samples.len() as u64 * 1_000 / TARGET_SAMPLE_RATE as u64) as u32
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }
}

/// Ordered clips played once or on repeat.
#[derive(Debug, Clone)]
pub struct Playlist {
    clips: Arc<Vec<AudioClip>>,
    looped: bool,
}

impl Playlist {
    pub fn new(clips: Vec<AudioClip>, looped: bool) -> Self {
        Self {
            clips: Arc::new(clips),
            looped,
        }
    }

    pub fn from_clip(clip: AudioClip, looped: bool) -> Self {
        Self::new(vec![clip], looped)
    }

    pub fn is_empty(&self) -> bool {
        self.clips.iter().all(AudioClip::is_empty)
    }

    pub fn clips(&self) -> &[AudioClip] {
        &self.clips
    }

    pub fn is_looped(&self) -> bool {
        self.looped
    }

    /// Start a new playback cursor over this playlist.
    pub fn play(&self) -> PlaybackSource {
        PlaybackSource {
            clips: self.clips.clone(),
            looped: self.looped,
            clip_index: 0,
            position: 0,
            finished: false,
        }
    }
}

/// Cursor producing fixed-size PCM frames from a playlist.
#[derive(Debug, Clone)]
pub struct PlaybackSource {
    clips: Arc<Vec<AudioClip>>,
    looped: bool,
    clip_index: usize,
    position: usize,
    finished: bool,
}

impl PlaybackSource {
    /// Next 20 ms frame, or `None` once a non-looped playlist is exhausted.
    pub fn next_frame(&mut self) -> Option<Vec<i16>> {
        self.next_frame_of(FRAME_SAMPLES)
    }

    /// Next frame with an explicit length; the tail frame is zero padded.
    pub fn next_frame_of(&mut self, frame: usize) -> Option<Vec<i16>> {
        if frame == 0 || self.finished || self.clips.is_empty() {
            return None;
        }
        let mut out = Vec::with_capacity(frame);
        while out.len() < frame {
            let clip = &self.clips[self.clip_index];
            let available = clip.samples.len().saturating_sub(self.position);
            if available == 0 {
                self.clip_index += 1;
                self.position = 0;
                if self.clip_index >= self.clips.len() {
                    if !self.looped {
                        self.finished = true;
                        break;
                    }
                    self.clip_index = 0;
                }
                continue;
            }
            let take = available.min(frame - out.len());
            out.extend_from_slice(&clip.samples[self.position..self.position + take]);
            self.position += take;
        }
        if out.is_empty() {
            self.finished = true;
            return None;
        }
        out.resize(frame, 0);
        Some(out)
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn reset(&mut self) {
        self.clip_index = 0;
        self.position = 0;
        self.finished = false;
    }
}

fn downmix<T: Copy>(samples: &[T], channels: u16, convert: impl Fn(T) -> i16) -> Vec<i16> {
    if channels <= 1 {
        return samples.iter().map(|&value| convert(value)).collect();
    }
    let channels = channels as usize;
    samples
        .chunks_exact(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|&value| convert(value) as i32).sum();
            (sum / channels as i32) as i16
        })
        .collect()
}

fn scale_int(value: i32, bits: u16) -> i16 {
    match bits {
        0..=8 => (value << 8) as i16,
        9..=16 => value as i16,
        17..=24 => (value >> 8) as i16,
        _ => (value >> 16) as i16,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(samples: usize, rate: u32, frequency: f64, amplitude: f64) -> Vec<i16> {
        (0..samples)
            .map(|index| {
                let phase = 2.0 * std::f64::consts::PI * frequency * index as f64 / rate as f64;
                (phase.sin() * amplitude) as i16
            })
            .collect()
    }

    fn wav_bytes(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
        let spec = hound::WavSpec {
            channels,
            sample_rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut buffer, spec).expect("wav writer");
            for &sample in samples {
                writer.write_sample(sample).expect("write sample");
            }
            writer.finalize().expect("finalize");
        }
        buffer.into_inner()
    }

    #[test]
    fn loads_wav_and_normalises_to_8k_mono() {
        let stereo = tone(3_200, 16_000, 440.0, 8_000.0);
        let bytes = wav_bytes(&stereo, 16_000, 2);
        let clip = AudioClip::from_wav(&bytes).expect("clip");
        assert!(
            (clip.samples().len() as i64 - 800).abs() <= 2,
            "expected ~800 samples, got {}",
            clip.samples().len()
        );
        assert!(clip.samples().iter().any(|&sample| sample != 0));
        assert!((clip.duration_ms() as i64 - 100).abs() <= 1);
    }

    #[test]
    fn rejects_invalid_and_empty_wav() {
        assert!(AudioClip::from_wav(b"not a wav file").is_err());
        let bytes = wav_bytes(&[], 8_000, 1);
        assert!(matches!(
            AudioClip::from_wav(&bytes),
            Err(PlaybackError::Empty)
        ));
    }

    #[test]
    fn frame_source_pads_tail_and_finishes() {
        let clip = AudioClip::from_pcm(vec![1_000i16; 400], 8_000);
        let playlist = Playlist::from_clip(clip, false);
        let mut source = playlist.play();
        let first = source.next_frame().expect("frame 1");
        let second = source.next_frame().expect("frame 2");
        let tail = source.next_frame().expect("padded tail");
        assert_eq!(first.len(), FRAME_SAMPLES);
        assert_eq!(second.len(), FRAME_SAMPLES);
        assert_eq!(tail[..80], [1_000i16; 80]);
        assert!(tail[80..].iter().all(|&sample| sample == 0));
        assert!(source.next_frame().is_none());
        assert!(source.is_finished());
    }

    #[test]
    fn looped_playlist_wraps_around() {
        let clip = AudioClip::from_pcm(vec![500i16; 320], 8_000);
        let mut source = Playlist::from_clip(clip, true).play();
        for _ in 0..6 {
            let frame = source.next_frame().expect("looped frame");
            assert!(frame.iter().all(|&sample| sample == 500));
        }
        assert!(!source.is_finished());
    }

    #[test]
    fn gain_scales_clip_samples() {
        let clip = AudioClip::from_pcm(vec![10_000i16, -10_000], 8_000).with_gain(0.5);
        assert_eq!(clip.samples(), &[5_000, -5_000]);
    }
}
