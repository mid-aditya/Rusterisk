//! Audio processing utilities for AI Bridge

use bytes::Bytes;
use std::sync::Arc;
use tracing::warn;

/// Audio format specification
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    /// 8kHz mono (telephony standard)
    Pcm8kHz,
    /// 16kHz mono (common for STT)
    Pcm16kHz,
    /// 48kHz mono (high quality)
    Pcm48kHz,
    /// Opus encoded
    Opus,
    /// μ-law (G.711)
    Mulaw,
    /// A-law (G.711)
    Alaw,
}

impl AudioFormat {
    pub fn sample_rate(&self) -> u32 {
        match self {
            AudioFormat::Pcm8kHz => 8000,
            AudioFormat::Pcm16kHz => 16000,
            AudioFormat::Pcm48kHz => 48000,
            AudioFormat::Opus => 48000, // Opus internal
            AudioFormat::Mulaw => 8000,
            AudioFormat::Alaw => 8000,
        }
    }

    pub fn channels(&self) -> u16 {
        1 // All mono for now
    }

    pub fn bytes_per_sample(&self) -> usize {
        match self {
            AudioFormat::Pcm8kHz | AudioFormat::Pcm16kHz | AudioFormat::Pcm48kHz => 2, // 16-bit
            AudioFormat::Opus => 0,                                                    // Variable
            AudioFormat::Mulaw | AudioFormat::Alaw => 1,                               // 8-bit
        }
    }
}

/// Audio configuration for a session
#[derive(Debug, Clone)]
pub struct AudioConfig {
    pub input_format: AudioFormat,
    pub output_format: AudioFormat,
    pub stt_format: AudioFormat, // Format expected by STT (usually 16kHz)
    pub tts_format: AudioFormat, // Format produced by TTS
    pub frame_size_ms: u32,      // Frame size in milliseconds
    pub vad_enabled: bool,       // Voice activity detection
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            input_format: AudioFormat::Pcm8kHz,
            output_format: AudioFormat::Pcm8kHz,
            stt_format: AudioFormat::Pcm16kHz,
            tts_format: AudioFormat::Pcm16kHz,
            frame_size_ms: 20,
            vad_enabled: true,
        }
    }
}

impl AudioConfig {
    /// Calculate frame size in samples
    pub fn frame_size_samples(&self, format: AudioFormat) -> usize {
        (format.sample_rate() as usize * self.frame_size_ms as usize) / 1000
    }

    /// Calculate frame size in bytes
    pub fn frame_size_bytes(&self, format: AudioFormat) -> usize {
        self.frame_size_samples(format) * format.bytes_per_sample()
    }
}

/// Audio frame with metadata
#[derive(Debug, Clone)]
pub struct AudioFrame {
    pub data: Bytes,
    pub format: AudioFormat,
    pub timestamp: u64, // Media timestamp
    pub sequence: u32,  // Sequence number
    pub marker: bool,   // Marker bit (end of talk spurt)
}

impl AudioFrame {
    pub fn new(data: Bytes, format: AudioFormat) -> Self {
        Self {
            data,
            format,
            timestamp: 0,
            sequence: 0,
            marker: false,
        }
    }

    pub fn samples(&self) -> usize {
        self.data.len() / self.format.bytes_per_sample()
    }

    pub fn duration_ms(&self) -> u32 {
        (self.samples() as u32 * 1000) / self.format.sample_rate()
    }
}

/// PCM format converter with resampling
pub struct PcmConverter {
    config: AudioConfig,
    input_buffer: Vec<i16>,
    output_buffer: Vec<i16>,
    resample_state: Option<ResampleState>,
}

struct ResampleState {
    ratio: f64,
    pos: f64,
    last_sample: i16,
}

impl PcmConverter {
    pub fn new(config: AudioConfig) -> Self {
        Self {
            config,
            input_buffer: Vec::new(),
            output_buffer: Vec::new(),
            resample_state: None,
        }
    }

    /// Convert audio from one format to another
    pub fn convert(&mut self, input: &[i16], from: AudioFormat, to: AudioFormat) -> Vec<i16> {
        if from == to {
            return input.to_vec();
        }

        // Handle μ-law / A-law decoding
        let pcm_input = match from {
            AudioFormat::Mulaw => decode_mulaw(input),
            AudioFormat::Alaw => decode_alaw(input),
            _ => input.to_vec(),
        };

        // Resample if needed
        let resampled = if from.sample_rate() != to.sample_rate() {
            self.resample(&pcm_input, from.sample_rate(), to.sample_rate())
        } else {
            pcm_input
        };

        // Handle μ-law / A-law encoding
        match to {
            AudioFormat::Mulaw => encode_mulaw(&resampled),
            AudioFormat::Alaw => encode_alaw(&resampled),
            _ => resampled,
        }
    }

    /// Convert from telephony format (8kHz) to STT format (16kHz)
    pub fn to_stt_format(&mut self, input: &[i16]) -> Vec<i16> {
        self.convert(input, self.config.input_format, self.config.stt_format)
    }

    /// Convert from TTS format to telephony format
    pub fn from_tts_format(&mut self, input: &[i16]) -> Vec<i16> {
        self.convert(input, self.config.tts_format, self.config.output_format)
    }

    /// Linear interpolation resampling
    fn resample(&mut self, input: &[i16], from_rate: u32, to_rate: u32) -> Vec<i16> {
        if from_rate == to_rate {
            return input.to_vec();
        }

        let ratio = from_rate as f64 / to_rate as f64;
        let output_len = (input.len() as f64 / ratio).ceil() as usize;
        let mut output = Vec::with_capacity(output_len);

        // Initialize or update resample state
        let state = self.resample_state.get_or_insert_with(|| ResampleState {
            ratio,
            pos: 0.0,
            last_sample: 0,
        });
        state.ratio = ratio;

        for i in 0..output_len {
            let src_pos = i as f64 * ratio;
            let idx = src_pos.floor() as usize;
            let frac = src_pos - idx as f64;

            if idx + 1 < input.len() {
                let s1 = input[idx] as f64;
                let s2 = input[idx + 1] as f64;
                let interpolated = s1 + (s2 - s1) * frac;
                output.push(interpolated as i16);
            } else if idx < input.len() {
                output.push(input[idx]);
            } else {
                output.push(0);
            }
        }

        output
    }
}

/// Decode μ-law to linear PCM
fn decode_mulaw(mulaw: &[i16]) -> Vec<i16> {
    // μ-law decode table (simplified)
    mulaw.iter().map(|&b| mulaw_to_linear(b as u8)).collect()
}

const MULAW_BIAS: i32 = 0x84;
const MULAW_CLIP: i32 = 32635;

fn mulaw_to_linear(mulaw: u8) -> i16 {
    let mu = !mulaw;
    let sign = (mu & 0x80) != 0;
    let exponent = (mu >> 4) & 0x07;
    let mantissa = mu & 0x0F;

    let mut sample = ((mantissa as i32) << 3) + MULAW_BIAS;
    sample <<= exponent;
    sample -= MULAW_BIAS;

    if sign {
        -(sample as i16)
    } else {
        sample as i16
    }
}

/// Decode A-law to linear PCM
fn decode_alaw(alaw: &[i16]) -> Vec<i16> {
    alaw.iter().map(|&b| alaw_to_linear(b as u8)).collect()
}

fn alaw_to_linear(alaw: u8) -> i16 {
    let sign = (alaw & 0x80) != 0;
    let exponent = (alaw >> 4) & 0x07;
    let mantissa = alaw & 0x0F;

    let mut sample: u16 = (mantissa << 4) as u16;
    if exponent != 0 {
        sample |= 0x100;
        sample <<= exponent - 1;
    }

    if sign {
        -(sample as i16)
    } else {
        sample as i16
    }
}

/// Encode linear PCM to μ-law
fn encode_mulaw(linear: &[i16]) -> Vec<i16> {
    linear.iter().map(|&s| linear_to_mulaw(s) as i16).collect()
}

fn linear_to_mulaw(sample: i16) -> u8 {
    let sign = if sample < 0 { 0x80 } else { 0 };
    let mut sample = (sample as i32).abs().min(MULAW_CLIP);
    sample += MULAW_BIAS;

    let mut exponent = 7;
    let mut exp_mask = 0x4000;
    while (sample & exp_mask) == 0 && exponent > 0 {
        exponent -= 1;
        exp_mask >>= 1;
    }

    let mantissa = ((sample >> (exponent + 3)) & 0x0F) as u8;
    let mu_law = sign | ((exponent as u8) << 4) | mantissa;
    !mu_law // μ-law uses inverted bits
}

/// Encode linear PCM to A-law
fn encode_alaw(linear: &[i16]) -> Vec<i16> {
    linear.iter().map(|&s| linear_to_alaw(s) as i16).collect()
}

fn linear_to_alaw(sample: i16) -> u8 {
    let mut sample = sample;
    let sign = if sample < 0 { 0x80 } else { 0 };
    if sample < 0 {
        sample = -sample;
    }
    sample = sample.min(32635);

    let mut exponent = 7;
    let mut exp_mask = 0x4000;
    while (sample & exp_mask) == 0 && exponent > 0 {
        exponent -= 1;
        exp_mask >>= 1;
    }

    let mantissa = if exponent == 0 {
        (sample >> 4) & 0x0F
    } else {
        (sample >> (exponent + 3)) & 0x0F
    };

    let a_law = sign | ((exponent as u8) << 4) | (mantissa as u8);
    a_law ^ 0x55 // A-law uses bit inversion on even bits
}

/// Voice Activity Detection (simple energy-based)
pub struct Vad {
    threshold: f32,
    frame_size: usize,
    hangover_frames: usize,
    hangover_count: usize,
    in_speech: bool,
}

impl Vad {
    pub fn new(threshold: f32, frame_size: usize) -> Self {
        Self {
            threshold,
            frame_size,
            hangover_frames: 10, // ~200ms at 20ms frames
            hangover_count: 0,
            in_speech: false,
        }
    }

    pub fn process(&mut self, frame: &[i16]) -> bool {
        // Calculate RMS energy
        let sum_sq: f64 = frame.iter().map(|&s| (s as f64).powi(2)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() as f32;

        let is_speech = rms > self.threshold;

        if is_speech {
            self.hangover_count = self.hangover_frames;
            self.in_speech = true;
        } else if self.hangover_count > 0 {
            self.hangover_count -= 1;
        } else {
            self.in_speech = false;
        }

        self.in_speech
    }

    pub fn reset(&mut self) {
        self.hangover_count = 0;
        self.in_speech = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_audio_config() {
        let config = AudioConfig::default();
        assert_eq!(config.frame_size_samples(AudioFormat::Pcm8kHz), 160);
        assert_eq!(config.frame_size_samples(AudioFormat::Pcm16kHz), 320);
        assert_eq!(config.frame_size_bytes(AudioFormat::Pcm8kHz), 320);
    }

    #[test]
    fn test_pcm_converter() {
        let config = AudioConfig::default();
        let mut converter = PcmConverter::new(config);

        // Test 8kHz to 16kHz conversion
        let input: Vec<i16> = (0..160)
            .map(|i| (i as f32 * 0.1).sin() as i16 * 1000)
            .collect();
        let output = converter.to_stt_format(&input);

        // Should have 2x samples
        assert_eq!(output.len(), 320);
    }

    #[test]
    fn test_mulaw_roundtrip() {
        let original: Vec<i16> = vec![0, 100, -100, 1000, -1000, 10000, -10000, 32000, -32000];
        let encoded = encode_mulaw(&original);
        let decoded = decode_mulaw(&encoded);

        // μ-law is lossy but should be close
        for (orig, dec) in original.iter().zip(decoded.iter()) {
            let diff = (orig - dec).abs();
            assert!(
                diff < 500,
                "μ-law roundtrip error too large: {} -> {}",
                orig,
                dec
            );
        }
    }

    #[test]
    fn test_vad() {
        let mut vad = Vad::new(100.0, 160);

        // Silence
        let silence = vec![0i16; 160];
        assert!(!vad.process(&silence));

        // Speech-like signal
        let speech: Vec<i16> = (0..160)
            .map(|i| ((i as f32 * 0.5).sin() * 5000.0) as i16)
            .collect();
        assert!(vad.process(&speech));

        // Back to silence - should still be in speech due to hangover
        assert!(vad.process(&silence));
    }
}
