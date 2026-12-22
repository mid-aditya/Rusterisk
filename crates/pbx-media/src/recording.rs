//! Call recording: mixed mono or split stereo WAV capture of both legs.
//!
//! Each direction is decoded to 8 kHz PCM with `PcmDecoder`, aligned, then
//! written as mono (average of both legs) or stereo (caller left, callee right).

use std::io::BufWriter;
use std::path::Path;

use thiserror::Error;

use crate::codec::{CodecError, PayloadCodec, PcmDecoder};

const SAMPLE_RATE: u32 = 8_000;

#[derive(Debug, Error)]
pub enum RecordingError {
    #[error("recording io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("recording wav error: {0}")]
    Wav(String),
    #[error(transparent)]
    Codec(#[from] CodecError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordingMode {
    /// Both legs summed into one channel.
    Mono,
    /// Caller on the left channel, callee on the right.
    Stereo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Caller,
    Callee,
}

/// Incremental WAV writer that aligns both legs before writing.
pub struct CallRecorder {
    writer: hound::WavWriter<BufWriter<std::fs::File>>,
    mode: RecordingMode,
    caller: Vec<i16>,
    callee: Vec<i16>,
    samples: u64,
}

impl CallRecorder {
    pub fn create(path: impl AsRef<Path>, mode: RecordingMode) -> Result<Self, RecordingError> {
        let spec = hound::WavSpec {
            channels: if mode == RecordingMode::Stereo { 2 } else { 1 },
            sample_rate: SAMPLE_RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let file = std::fs::File::create(path)?;
        let writer = hound::WavWriter::new(BufWriter::new(file), spec)
            .map_err(|error| RecordingError::Wav(error.to_string()))?;
        Ok(Self {
            writer,
            mode,
            caller: Vec::new(),
            callee: Vec::new(),
            samples: 0,
        })
    }

    pub fn write_caller(&mut self, pcm: &[i16]) -> Result<(), RecordingError> {
        self.caller.extend_from_slice(pcm);
        self.flush()
    }

    pub fn write_callee(&mut self, pcm: &[i16]) -> Result<(), RecordingError> {
        self.callee.extend_from_slice(pcm);
        self.flush()
    }

    /// Recorded frames (8 kHz samples per channel).
    pub fn samples(&self) -> u64 {
        self.samples
    }

    pub fn duration_ms(&self) -> u64 {
        self.samples * 1_000 / SAMPLE_RATE as u64
    }

    /// Flush remaining audio (shorter leg padded with silence) and finalise.
    pub fn finish(mut self) -> Result<(), RecordingError> {
        let aligned = self.caller.len().max(self.callee.len());
        if aligned > 0 {
            self.caller.resize(aligned, 0);
            self.callee.resize(aligned, 0);
            self.flush()?;
        }
        self.writer
            .finalize()
            .map_err(|error| RecordingError::Wav(error.to_string()))
    }

    fn flush(&mut self) -> Result<(), RecordingError> {
        let aligned = self.caller.len().min(self.callee.len());
        if aligned == 0 {
            return Ok(());
        }
        for index in 0..aligned {
            let caller = self.caller[index];
            let callee = self.callee[index];
            match self.mode {
                RecordingMode::Mono => {
                    let mixed = ((caller as i32 + callee as i32) / 2) as i16;
                    self.writer
                        .write_sample(mixed)
                        .map_err(|error| RecordingError::Wav(error.to_string()))?;
                }
                RecordingMode::Stereo => {
                    self.writer
                        .write_sample(caller)
                        .map_err(|error| RecordingError::Wav(error.to_string()))?;
                    self.writer
                        .write_sample(callee)
                        .map_err(|error| RecordingError::Wav(error.to_string()))?;
                }
            }
        }
        self.caller.drain(..aligned);
        self.callee.drain(..aligned);
        self.samples += aligned as u64;
        Ok(())
    }
}

/// Per-call recorder fed with inbound RTP packets from both legs.
pub struct RecordingSlot {
    recorder: CallRecorder,
    caller: DirectionRecorder,
    callee: DirectionRecorder,
}

struct DirectionRecorder {
    payload_type: u8,
    decoder: PcmDecoder,
}

impl RecordingSlot {
    pub fn create(
        path: impl AsRef<Path>,
        mode: RecordingMode,
        caller: PayloadCodec,
        callee: PayloadCodec,
    ) -> Result<Self, RecordingError> {
        Ok(Self {
            recorder: CallRecorder::create(path, mode)?,
            caller: DirectionRecorder {
                payload_type: caller.payload_type,
                decoder: PcmDecoder::new(caller.codec)?,
            },
            callee: DirectionRecorder {
                payload_type: callee.payload_type,
                decoder: PcmDecoder::new(callee.codec)?,
            },
        })
    }

    /// Record one inbound RTP packet; non-media payload types are ignored.
    pub fn push(&mut self, direction: Direction, packet: &[u8]) -> Result<(), RecordingError> {
        if packet.len() < 12 {
            return Ok(());
        }
        let source = match direction {
            Direction::Caller => &mut self.caller,
            Direction::Callee => &mut self.callee,
        };
        if packet[1] & 0x7F != source.payload_type {
            return Ok(());
        }
        let payload = crate::codec::rtp_payload(packet)?;
        let pcm = source.decoder.decode_8k(payload)?;
        match direction {
            Direction::Caller => self.recorder.write_caller(&pcm),
            Direction::Callee => self.recorder.write_callee(&pcm),
        }
    }

    pub fn samples(&self) -> u64 {
        self.recorder.samples()
    }

    pub fn finish(self) -> Result<(), RecordingError> {
        self.recorder.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{mulaw_encode, Codec};

    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rusterisk-recording-{name}-{}.wav",
            fastrand::u64(..)
        ))
    }

    fn read_wav(path: &Path) -> (hound::WavSpec, Vec<i16>) {
        let mut reader = hound::WavReader::open(path).expect("wav reader");
        let spec = reader.spec();
        let samples: Vec<i16> = reader
            .samples::<i16>()
            .map(|s| s.expect("sample"))
            .collect();
        (spec, samples)
    }

    #[test]
    fn writes_stereo_with_caller_on_the_left() {
        let path = temp_path("stereo");
        let mut recorder = CallRecorder::create(&path, RecordingMode::Stereo).expect("recorder");
        recorder.write_caller(&[1_000i16; 160]).expect("caller");
        recorder.write_callee(&[3_000i16; 160]).expect("callee");
        assert_eq!(recorder.samples(), 160);
        assert_eq!(recorder.duration_ms(), 20);
        recorder.finish().expect("finish");

        let (spec, samples) = read_wav(&path);
        assert_eq!(spec.channels, 2);
        assert_eq!(spec.sample_rate, 8_000);
        assert_eq!(samples.len(), 320);
        assert_eq!(samples[0], 1_000);
        assert_eq!(samples[1], 3_000);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn mixes_both_legs_in_mono_and_pads_the_shorter_side() {
        let path = temp_path("mono");
        let mut recorder = CallRecorder::create(&path, RecordingMode::Mono).expect("recorder");
        recorder.write_caller(&[2_000i16; 160]).expect("caller");
        recorder.write_callee(&[1_000i16; 80]).expect("callee");
        assert_eq!(recorder.samples(), 80);
        recorder.finish().expect("finish");

        let (spec, samples) = read_wav(&path);
        assert_eq!(spec.channels, 1);
        assert_eq!(samples.len(), 160);
        assert!(samples[..80].iter().all(|&sample| sample == 1_500));
        assert!(samples[80..].iter().all(|&sample| sample == 1_000));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn records_rtp_packets_and_ignores_other_payload_types() {
        let path = temp_path("slot");
        let mut slot = RecordingSlot::create(
            &path,
            RecordingMode::Stereo,
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Pcmu, 0),
        )
        .expect("slot");

        let pcmu: Vec<u8> = [1_000i16; 160]
            .iter()
            .map(|&sample| mulaw_encode(sample))
            .collect();
        let mut packet = vec![0x80, 0x00];
        packet.extend_from_slice(&1u16.to_be_bytes());
        packet.extend_from_slice(&160u32.to_be_bytes());
        packet.extend_from_slice(&0x1122_3344u32.to_be_bytes());
        packet.extend_from_slice(&pcmu);
        slot.push(Direction::Caller, &packet).expect("caller");
        slot.push(Direction::Callee, &packet).expect("callee");

        let mut dtmf = packet.clone();
        dtmf[1] = 101;
        slot.push(Direction::Caller, &dtmf).expect("dtmf ignored");

        assert_eq!(slot.samples(), 160);
        slot.finish().expect("finish");
        let (_, samples) = read_wav(&path);
        assert_eq!(samples.len(), 320);
        let _ = std::fs::remove_file(path);
    }
}
