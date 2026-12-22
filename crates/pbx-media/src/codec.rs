//! Telephony audio codecs and PCM transcoding.
//!
//! Supports G.711 µ-law (PCMU), G.711 A-law (PCMA), G.722 (64 kbit/s
//! SB-ADPCM) and Opus, plus a transcoding pipeline that converts RTP
//! payloads between codecs negotiated on each leg of a call.

use thiserror::Error;

pub use oxideav_g722::{Decoder as G722Decoder, Encoder as G722Encoder};

/// Frame duration used by the transcoding pipeline.
pub const FRAME_DURATION_MS: u32 = 20;
/// Sample rate Opus runs at internally and on the wire.
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Samples in a 20 ms Opus frame.
pub const OPUS_FRAME_SAMPLES: usize = 960;
/// Conventional dynamic payload type for Opus.
pub const DEFAULT_OPUS_PAYLOAD_TYPE: u8 = 111;

const OPUS_MAX_PACKET_BYTES: usize = 4096;
const OPUS_MAX_SAMPLES: usize = 5_760;
const MULAW_BIAS: i32 = 0x84;
const MULAW_CLIP: i32 = 32_635;
const ALAW_CLIP: i32 = 32_767;
const ALAW_SEG_END: [i32; 8] = [0xFF, 0x1FF, 0x3FF, 0x7FF, 0xFFF, 0x1FFF, 0x3FFF, 0x7FFF];

#[derive(Debug, Error)]
pub enum CodecError {
    #[error("unsupported codec {0}")]
    UnsupportedCodec(&'static str),
    #[error("opus error: {0}")]
    Opus(String),
    #[error("rtp error: {0}")]
    Rtp(&'static str),
}

/// Audio codecs the relay can terminate and transcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// G.711 µ-law.
    Pcmu,
    /// G.711 A-law.
    Pcma,
    /// G.722 wideband SB-ADPCM.
    G722,
    /// Opus.
    Opus,
}

impl Codec {
    pub fn encoding_name(self) -> &'static str {
        match self {
            Codec::Pcmu => "PCMU",
            Codec::Pcma => "PCMA",
            Codec::G722 => "G722",
            Codec::Opus => "opus",
        }
    }

    /// Resolve a codec from an SDP `rtpmap`/`a=fmtp` encoding name.
    pub fn from_encoding_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_uppercase().as_str() {
            "PCMU" | "G711U" | "ULAW" => Some(Codec::Pcmu),
            "PCMA" | "G711A" | "ALAW" => Some(Codec::Pcma),
            "G722" => Some(Codec::G722),
            "OPUS" => Some(Codec::Opus),
            _ => None,
        }
    }

    /// Resolve a codec from a static RTP payload type.
    pub fn from_payload_type(payload_type: u8) -> Option<Self> {
        match payload_type {
            0 => Some(Codec::Pcmu),
            8 => Some(Codec::Pcma),
            9 => Some(Codec::G722),
            _ => None,
        }
    }

    /// Static payload type, or the conventional dynamic one for Opus.
    pub fn payload_type(self) -> u8 {
        match self {
            Codec::Pcmu => 0,
            Codec::Pcma => 8,
            Codec::G722 => 9,
            Codec::Opus => DEFAULT_OPUS_PAYLOAD_TYPE,
        }
    }

    /// RTP timestamp clock rate.
    pub fn rtp_clock_rate(self) -> u32 {
        match self {
            Codec::Pcmu | Codec::Pcma | Codec::G722 => 8_000,
            Codec::Opus => OPUS_SAMPLE_RATE,
        }
    }

    /// PCM sample rate produced by the decoder.
    pub fn pcm_sample_rate(self) -> u32 {
        match self {
            Codec::Pcmu | Codec::Pcma => 8_000,
            Codec::G722 => 16_000,
            Codec::Opus => OPUS_SAMPLE_RATE,
        }
    }

    /// Number of PCM samples in a 20 ms frame.
    pub fn samples_per_frame(self) -> usize {
        (self.pcm_sample_rate() as usize * FRAME_DURATION_MS as usize) / 1000
    }

    /// Expected payload size of a 20 ms frame in bytes, if fixed.
    pub fn frame_bytes(self) -> Option<usize> {
        match self {
            Codec::Pcmu | Codec::Pcma => Some(160),
            Codec::G722 => Some(160),
            Codec::Opus => None,
        }
    }
}

impl std::fmt::Display for Codec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.encoding_name())
    }
}

/// A codec paired with the payload type negotiated for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadCodec {
    pub codec: Codec,
    pub payload_type: u8,
}

impl PayloadCodec {
    pub fn new(codec: Codec, payload_type: u8) -> Self {
        Self {
            codec,
            payload_type,
        }
    }
}

pub fn mulaw_encode(sample: i16) -> u8 {
    let mut pcm = sample as i32;
    let sign = if pcm < 0 { 0x80u8 } else { 0 };
    if pcm < 0 {
        pcm = -pcm;
    }
    if pcm > MULAW_CLIP {
        pcm = MULAW_CLIP;
    }
    let biased = pcm + MULAW_BIAS;
    let exponent = (31 - ((biased >> 7) as u32).leading_zeros()).min(7) as i32;
    let mantissa = ((biased >> (exponent + 3)) & 0x0F) as u8;
    !(sign | ((exponent as u8) << 4) | mantissa)
}

pub fn mulaw_decode(byte: u8) -> i16 {
    let value = !byte;
    let sign = value & 0x80;
    let exponent = ((value >> 4) & 0x07) as i32;
    let mantissa = value & 0x0F;
    let mut sample = ((mantissa as i32) << 3) + MULAW_BIAS;
    sample <<= exponent;
    sample -= MULAW_BIAS;
    if sign != 0 {
        -(sample as i16)
    } else {
        sample as i16
    }
}

pub fn alaw_encode(sample: i16) -> u8 {
    let mut pcm = sample as i32;
    let mask = if pcm >= 0 { 0xD5u8 } else { 0x55u8 };
    if pcm < 0 {
        pcm = -pcm - 1;
    }
    if pcm > ALAW_CLIP {
        pcm = ALAW_CLIP;
    }
    let mut segment = 0usize;
    while segment < ALAW_SEG_END.len() && pcm > ALAW_SEG_END[segment] {
        segment += 1;
    }
    if segment >= ALAW_SEG_END.len() {
        return 0x7F ^ mask;
    }
    let mut encoded = (segment as u8) << 4;
    if segment < 2 {
        encoded |= ((pcm >> 4) & 0x0F) as u8;
    } else {
        encoded |= ((pcm >> (segment + 3)) & 0x0F) as u8;
    }
    encoded ^ mask
}

pub fn alaw_decode(byte: u8) -> i16 {
    let value = byte ^ 0x55;
    let mut sample = ((value & 0x0F) as i32) << 4;
    let segment = (value & 0x70) >> 4;
    match segment {
        0 => sample += 8,
        1 => sample += 0x108,
        _ => sample = (sample + 0x108) << (segment - 1),
    }
    if value & 0x80 != 0 {
        sample as i16
    } else {
        -(sample as i16)
    }
}

/// Streaming linear interpolation resampler with phase carried across blocks.
pub struct Resampler {
    ratio: f64,
    position: f64,
    previous: f64,
    primed: bool,
}

impl Resampler {
    pub fn new(from_rate: u32, to_rate: u32) -> Self {
        let ratio = if from_rate == 0 || to_rate == 0 {
            1.0
        } else {
            from_rate as f64 / to_rate as f64
        };
        Self {
            ratio,
            position: 0.0,
            previous: 0.0,
            primed: false,
        }
    }

    fn is_identity(&self) -> bool {
        (self.ratio - 1.0).abs() < f64::EPSILON
    }

    pub fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        if input.is_empty() {
            return;
        }
        if self.is_identity() {
            out.extend_from_slice(input);
            return;
        }
        if !self.primed {
            self.previous = input[0] as f64;
            self.primed = true;
        }
        let len = input.len() as f64;
        let mut position = self.position;
        while position < len {
            let index = position.floor();
            let fraction = position - index;
            let left = if index < 0.0 {
                self.previous
            } else {
                input[index as usize] as f64
            };
            let right = if index + 1.0 < len {
                input[(index as usize) + 1] as f64
            } else {
                input[input.len() - 1] as f64
            };
            let sample = left + (right - left) * fraction;
            out.push(sample.round().clamp(i16::MIN as f64, i16::MAX as f64) as i16);
            position += self.ratio;
        }
        self.position = position - len;
        self.previous = input[input.len() - 1] as f64;
    }
}

/// Opus encoder/decoder pair operating on 48 kHz mono 20 ms frames.
pub struct OpusState {
    encoder: opus::Encoder,
    decoder: opus::Decoder,
    frame: Vec<i16>,
}

impl OpusState {
    pub fn new() -> Result<Self, CodecError> {
        let encoder = opus::Encoder::new(
            OPUS_SAMPLE_RATE,
            opus::Channels::Mono,
            opus::Application::Voip,
        )
        .map_err(|error| CodecError::Opus(error.to_string()))?;
        let decoder = opus::Decoder::new(OPUS_SAMPLE_RATE, opus::Channels::Mono)
            .map_err(|error| CodecError::Opus(error.to_string()))?;
        Ok(Self {
            encoder,
            decoder,
            frame: Vec::new(),
        })
    }

    /// Encode up to one 20 ms frame; shorter input is padded with silence.
    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, CodecError> {
        if pcm.is_empty() {
            return Ok(Vec::new());
        }
        let mut frame = std::mem::take(&mut self.frame);
        frame.clear();
        frame.extend_from_slice(&pcm[..pcm.len().min(OPUS_FRAME_SAMPLES)]);
        if frame.len() < OPUS_FRAME_SAMPLES {
            frame.resize(OPUS_FRAME_SAMPLES, 0);
        }
        let result = self
            .encoder
            .encode_vec(&frame, OPUS_MAX_PACKET_BYTES)
            .map_err(|error| CodecError::Opus(error.to_string()));
        self.frame = frame;
        result
    }

    /// Decode one Opus packet into 48 kHz PCM.
    pub fn decode(&mut self, payload: &[u8], out: &mut Vec<i16>) -> Result<(), CodecError> {
        let mut buffer = vec![0i16; OPUS_MAX_SAMPLES];
        let samples = self
            .decoder
            .decode(payload, &mut buffer, false)
            .map_err(|error| CodecError::Opus(error.to_string()))?;
        out.extend_from_slice(&buffer[..samples]);
        Ok(())
    }
}

/// Converts PCM payloads between two codecs, resampling as needed.
pub struct Transcoder {
    from: Codec,
    to: Codec,
    resampler: Resampler,
    opus: Option<OpusState>,
    g722_encoder: Option<G722Encoder>,
    g722_decoder: Option<G722Decoder>,
    pcm: Vec<i16>,
    resampled: Vec<i16>,
    last_pcm: Vec<i16>,
}

impl Transcoder {
    pub fn new(from: Codec, to: Codec) -> Result<Self, CodecError> {
        let opus = if from == Codec::Opus || to == Codec::Opus {
            Some(OpusState::new()?)
        } else {
            None
        };
        Ok(Self {
            from,
            to,
            resampler: Resampler::new(from.pcm_sample_rate(), to.pcm_sample_rate()),
            opus,
            g722_encoder: (to == Codec::G722).then(G722Encoder::new),
            g722_decoder: (from == Codec::G722)
                .then(|| G722Decoder::new(oxideav_g722::Mode::Mode1)),
            pcm: Vec::new(),
            resampled: Vec::new(),
            last_pcm: Vec::new(),
        })
    }

    /// Transform one media payload from the inbound to the outbound codec.
    pub fn transcode(&mut self, payload: &[u8]) -> Result<Vec<u8>, CodecError> {
        let mut pcm = std::mem::take(&mut self.pcm);
        pcm.clear();
        self.decode(payload, &mut pcm)?;
        self.last_pcm.clear();
        self.last_pcm.extend_from_slice(&pcm);
        let out = self.encode_frame(&pcm);
        self.pcm = pcm;
        out
    }

    /// Build a replacement payload for a lost inbound packet (packet loss
    /// concealment).
    ///
    /// Opus uses the codec's native concealment; G.711/G.722 repeat the last
    /// decoded frame with 0.6 gain, or emit silence before the first packet.
    pub fn conceal(&mut self) -> Result<Vec<u8>, CodecError> {
        let mut pcm = Vec::new();
        if self.from == Codec::Opus {
            let opus = self
                .opus
                .as_mut()
                .ok_or(CodecError::UnsupportedCodec("opus"))?;
            opus.decode(&[], &mut pcm)?;
        } else if self.last_pcm.is_empty() {
            pcm.resize(self.from.samples_per_frame(), 0);
        } else {
            pcm.extend(
                self.last_pcm
                    .iter()
                    .map(|&sample| (sample as f64 * 0.6) as i16),
            );
        }
        self.last_pcm.clear();
        self.last_pcm.extend_from_slice(&pcm);
        self.encode_frame(&pcm)
    }

    fn encode_frame(&mut self, pcm: &[i16]) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::new();
        if self.from.pcm_sample_rate() == self.to.pcm_sample_rate() {
            self.encode(pcm, &mut out)?;
        } else {
            let mut resampled = std::mem::take(&mut self.resampled);
            resampled.clear();
            self.resampler.process(pcm, &mut resampled);
            self.encode(&resampled, &mut out)?;
            self.resampled = resampled;
        }
        Ok(out)
    }

    fn decode(&mut self, payload: &[u8], out: &mut Vec<i16>) -> Result<(), CodecError> {
        match self.from {
            Codec::Pcmu => {
                out.extend(payload.iter().map(|&byte| mulaw_decode(byte)));
                Ok(())
            }
            Codec::Pcma => {
                out.extend(payload.iter().map(|&byte| alaw_decode(byte)));
                Ok(())
            }
            Codec::G722 => {
                let decoder = self
                    .g722_decoder
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("G722"))?;
                out.extend_from_slice(&decoder.decode_pcm16(payload));
                Ok(())
            }
            Codec::Opus => {
                let opus = self
                    .opus
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("opus"))?;
                opus.decode(payload, out)
            }
        }
    }

    fn encode(&mut self, pcm: &[i16], out: &mut Vec<u8>) -> Result<(), CodecError> {
        match self.to {
            Codec::Pcmu => {
                out.extend(pcm.iter().map(|&sample| mulaw_encode(sample)));
                Ok(())
            }
            Codec::Pcma => {
                out.extend(pcm.iter().map(|&sample| alaw_encode(sample)));
                Ok(())
            }
            Codec::G722 => {
                let encoder = self
                    .g722_encoder
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("G722"))?;
                out.extend_from_slice(&encoder.encode_pcm16(pcm));
                Ok(())
            }
            Codec::Opus => {
                let opus = self
                    .opus
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("opus"))?;
                out.extend_from_slice(&opus.encode(pcm)?);
                Ok(())
            }
        }
    }
}

/// Encodes PCM frames into one codec, for playback and announcements.
pub struct PcmEncoder {
    codec: Codec,
    opus: Option<OpusState>,
    g722: Option<G722Encoder>,
}

impl PcmEncoder {
    pub fn new(codec: Codec) -> Result<Self, CodecError> {
        Ok(Self {
            codec,
            opus: (codec == Codec::Opus).then(OpusState::new).transpose()?,
            g722: (codec == Codec::G722).then(G722Encoder::new),
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn encode(&mut self, pcm: &[i16]) -> Result<Vec<u8>, CodecError> {
        let mut out = Vec::new();
        match self.codec {
            Codec::Pcmu => out.extend(pcm.iter().map(|&sample| mulaw_encode(sample))),
            Codec::Pcma => out.extend(pcm.iter().map(|&sample| alaw_encode(sample))),
            Codec::G722 => {
                let encoder = self
                    .g722
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("G722"))?;
                out.extend_from_slice(&encoder.encode_pcm16(pcm));
            }
            Codec::Opus => {
                let opus = self
                    .opus
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("opus"))?;
                out.extend_from_slice(&opus.encode(pcm)?);
            }
        }
        Ok(out)
    }
}

/// Decodes codec payloads to 8 kHz PCM for recording and analysis.
pub struct PcmDecoder {
    codec: Codec,
    opus: Option<OpusState>,
    g722: Option<G722Decoder>,
    resampler: Option<Resampler>,
}

impl PcmDecoder {
    pub fn new(codec: Codec) -> Result<Self, CodecError> {
        Ok(Self {
            codec,
            opus: (codec == Codec::Opus).then(OpusState::new).transpose()?,
            g722: (codec == Codec::G722).then(|| G722Decoder::new(oxideav_g722::Mode::Mode1)),
            resampler: (codec.pcm_sample_rate() != 8_000)
                .then(|| Resampler::new(codec.pcm_sample_rate(), 8_000)),
        })
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    pub fn decode_8k(&mut self, payload: &[u8]) -> Result<Vec<i16>, CodecError> {
        let mut pcm = Vec::new();
        match self.codec {
            Codec::Pcmu => pcm.extend(payload.iter().map(|&byte| mulaw_decode(byte))),
            Codec::Pcma => pcm.extend(payload.iter().map(|&byte| alaw_decode(byte))),
            Codec::G722 => {
                let decoder = self
                    .g722
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("G722"))?;
                pcm.extend_from_slice(&decoder.decode_pcm16(payload));
            }
            Codec::Opus => {
                let opus = self
                    .opus
                    .as_mut()
                    .ok_or(CodecError::UnsupportedCodec("opus"))?;
                opus.decode(payload, &mut pcm)?;
            }
        }
        if let Some(resampler) = self.resampler.as_mut() {
            let mut resampled = Vec::new();
            resampler.process(&pcm, &mut resampled);
            Ok(resampled)
        } else {
            Ok(pcm)
        }
    }
}

/// RTP payload of a packet, with padding and header extensions stripped.
pub fn rtp_payload(packet: &[u8]) -> Result<&[u8], CodecError> {
    let header_len = rtp_header_len(packet)?;
    let mut end = packet.len();
    if packet[0] & 0x20 != 0 {
        let pad = *packet
            .last()
            .ok_or(CodecError::Rtp("missing padding length"))? as usize;
        if pad == 0 || pad > end - header_len {
            return Err(CodecError::Rtp("invalid RTP padding"));
        }
        end -= pad;
    }
    Ok(&packet[header_len..end])
}

/// Maps RTP timestamps between two clock rates.
struct RtpTimestampMapper {
    from_rate: u32,
    to_rate: u32,
    base: Option<(u32, u32)>,
}

impl RtpTimestampMapper {
    fn new(from_rate: u32, to_rate: u32) -> Self {
        Self {
            from_rate,
            to_rate,
            base: None,
        }
    }

    fn map(&mut self, timestamp: u32) -> u32 {
        if self.from_rate == self.to_rate {
            return timestamp;
        }
        match self.base {
            None => {
                self.base = Some((timestamp, timestamp));
                timestamp
            }
            Some((from_base, to_base)) => {
                let delta = timestamp.wrapping_sub(from_base) as u64;
                let scaled = delta * self.to_rate as u64 / self.from_rate as u64;
                to_base.wrapping_add(scaled as u32)
            }
        }
    }
}

/// Transcodes RTP packets in one direction of a relayed stream.
pub struct RtpTranscoder {
    inbound: PayloadCodec,
    outbound: PayloadCodec,
    transcoder: Option<Transcoder>,
    timestamps: RtpTimestampMapper,
    dtmf: Option<(u8, u8)>,
}

impl RtpTranscoder {
    pub fn new(inbound: PayloadCodec, outbound: PayloadCodec) -> Result<Self, CodecError> {
        let transcoder = if inbound.codec == outbound.codec {
            None
        } else {
            Some(Transcoder::new(inbound.codec, outbound.codec)?)
        };
        Ok(Self {
            inbound,
            outbound,
            transcoder,
            timestamps: RtpTimestampMapper::new(
                inbound.codec.rtp_clock_rate(),
                outbound.codec.rtp_clock_rate(),
            ),
            dtmf: None,
        })
    }

    /// Rewrite telephone-event payload types between legs; payload is untouched.
    pub fn set_dtmf(&mut self, inbound: Option<u8>, outbound: Option<u8>) {
        self.dtmf = match (inbound, outbound) {
            (Some(inbound), Some(outbound)) if inbound != outbound => Some((inbound, outbound)),
            _ => None,
        };
    }

    /// Build a concealment packet for a lost inbound packet.
    ///
    /// Returns `None` when the legs share a codec (nothing is decoded, so there
    /// is no codec state to conceal with).
    pub fn conceal(&mut self, sequence: u16, timestamp: u32, ssrc: u32) -> Option<Vec<u8>> {
        let transcoder = self.transcoder.as_mut()?;
        let payload = transcoder.conceal().ok()?;
        if payload.is_empty() {
            return None;
        }
        let timestamp = self.timestamps.map(timestamp);
        let mut packet = Vec::with_capacity(12 + payload.len());
        packet.push(0x80);
        packet.push(self.outbound.payload_type & 0x7F);
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&ssrc.to_be_bytes());
        packet.extend_from_slice(&payload);
        Some(packet)
    }

    /// Rewrite payload type, timestamp clock and payload of one RTP packet.
    ///
    /// Telephone-event packets are forwarded untouched apart from the payload
    /// type mapping; other payload types (comfort noise) are returned as-is.
    pub fn rewrite(&mut self, packet: &[u8]) -> Result<Vec<u8>, CodecError> {
        let header_len = rtp_header_len(packet)?;
        let payload_type = packet[1] & 0x7F;
        if let Some((inbound_dtmf, outbound_dtmf)) = self.dtmf {
            if payload_type == inbound_dtmf {
                let mut out = packet.to_vec();
                out[1] = (packet[1] & 0x80) | (outbound_dtmf & 0x7F);
                return Ok(out);
            }
        }
        if payload_type != self.inbound.payload_type {
            return Ok(packet.to_vec());
        }
        let mut end = packet.len();
        let mut padded = false;
        if packet[0] & 0x20 != 0 {
            let pad = *packet
                .last()
                .ok_or(CodecError::Rtp("missing padding length"))? as usize;
            if pad == 0 || pad > end - header_len {
                return Err(CodecError::Rtp("invalid RTP padding"));
            }
            end -= pad;
            padded = true;
        }
        let payload = match self.transcoder.as_mut() {
            Some(transcoder) => transcoder.transcode(&packet[header_len..end])?,
            None => packet[header_len..end].to_vec(),
        };
        let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
        let timestamp = self.timestamps.map(timestamp);

        let mut out = Vec::with_capacity(header_len + payload.len());
        out.extend_from_slice(&packet[..header_len]);
        if padded {
            out[0] &= !0x20;
        }
        out[1] = (packet[1] & 0x80) | (self.outbound.payload_type & 0x7F);
        out[4..8].copy_from_slice(&timestamp.to_be_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }
}

fn rtp_header_len(packet: &[u8]) -> Result<usize, CodecError> {
    if packet.len() < 12 {
        return Err(CodecError::Rtp("packet shorter than RTP header"));
    }
    if packet[0] >> 6 != 2 {
        return Err(CodecError::Rtp("unsupported RTP version"));
    }
    let csrc_count = (packet[0] & 0x0F) as usize;
    let mut len = 12 + csrc_count * 4;
    if packet[0] & 0x10 != 0 {
        if packet.len() < len + 4 {
            return Err(CodecError::Rtp("truncated RTP extension header"));
        }
        let extension_len = u16::from_be_bytes([packet[len + 2], packet[len + 3]]) as usize;
        len += 4 + extension_len * 4;
    }
    if len > packet.len() {
        return Err(CodecError::Rtp("truncated RTP header"));
    }
    Ok(len)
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

    fn snr_db(reference: &[i16], actual: &[i16], max_lag: usize) -> f64 {
        let mut best = f64::NEG_INFINITY;
        for lag in 0..=max_lag {
            if lag >= actual.len() {
                break;
            }
            let compare = reference.len().min(actual.len() - lag);
            if compare < 32 {
                break;
            }
            let mut signal = 0.0;
            let mut noise = 0.0;
            for index in 0..compare {
                let expected = reference[index] as f64;
                let received = actual[index + lag] as f64;
                signal += expected * expected;
                let error = expected - received;
                noise += error * error;
            }
            if noise <= 0.0 {
                return f64::INFINITY;
            }
            best = best.max(10.0 * (signal / noise).log10());
        }
        best
    }

    #[test]
    fn codec_frame_sizes_follow_telephony_clocks() {
        assert_eq!(Codec::Pcmu.samples_per_frame(), 160);
        assert_eq!(Codec::Pcma.frame_bytes(), Some(160));
        assert_eq!(Codec::G722.pcm_sample_rate(), 16_000);
        assert_eq!(Codec::G722.rtp_clock_rate(), 8_000);
        assert_eq!(Codec::G722.frame_bytes(), Some(160));
        assert_eq!(Codec::Opus.samples_per_frame(), 960);
        assert_eq!(Codec::Opus.frame_bytes(), None);
        assert_eq!(Codec::from_encoding_name("OpUs"), Some(Codec::Opus));
        assert_eq!(Codec::from_payload_type(9), Some(Codec::G722));
        assert_eq!(Codec::from_payload_type(101), None);
    }

    #[test]
    fn g711_mulaw_matches_reference_values() {
        assert_eq!(mulaw_encode(0), 0xFF);
        assert_eq!(mulaw_decode(0x00), -32_124);
        assert_eq!(mulaw_decode(0x80), 32_124);
        assert_eq!(mulaw_decode(0xFF), 0);
    }

    #[test]
    fn g711_alaw_matches_reference_values() {
        assert_eq!(alaw_encode(0), 0xD5);
        assert_eq!(alaw_decode(0xD5), 8);
        assert_eq!(alaw_decode(0x55), -8);
    }

    #[test]
    fn g711_roundtrip_stays_within_quantization_noise() {
        let input = tone(320, 8_000, 440.0, 8_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let decoded: Vec<i16> = pcmu.iter().map(|&byte| mulaw_decode(byte)).collect();
        assert!(snr_db(&input, &decoded, 0) > 30.0);

        let pcma: Vec<u8> = input.iter().map(|&sample| alaw_encode(sample)).collect();
        let decoded: Vec<i16> = pcma.iter().map(|&byte| alaw_decode(byte)).collect();
        assert!(snr_db(&input, &decoded, 0) > 30.0);
    }

    #[test]
    fn g722_roundtrip_preserves_tone() {
        let input = tone(1_280, 16_000, 1_000.0, 10_000.0);
        let mut encoder = G722Encoder::new();
        let encoded = encoder.encode_pcm16(&input);
        assert_eq!(encoded.len(), input.len() / 2);
        let mut decoder = G722Decoder::new(oxideav_g722::Mode::Mode1);
        let decoded = decoder.decode_pcm16(&encoded);
        assert_eq!(decoded.len(), input.len());
        assert!(
            snr_db(&input[160..], &decoded[160..], 64) > 15.0,
            "G.722 SNR too low"
        );
    }

    #[test]
    fn opus_roundtrip_preserves_tone() {
        let input = tone(OPUS_FRAME_SAMPLES * 6, OPUS_SAMPLE_RATE, 1_000.0, 10_000.0);
        let mut state = OpusState::new().expect("opus state");
        let mut decoded = Vec::new();
        for frame in input.chunks(OPUS_FRAME_SAMPLES) {
            let encoded = state.encode(frame).expect("encode");
            assert!(!encoded.is_empty());
            state.decode(&encoded, &mut decoded).expect("decode");
        }
        assert_eq!(decoded.len(), input.len());
        assert!(
            snr_db(&input[960..], &decoded[960..], 960) > 12.0,
            "Opus SNR too low"
        );
    }

    #[test]
    fn transcoder_converts_pcmu_to_g722_and_back() {
        let input = tone(320, 8_000, 500.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let reference: Vec<i16> = pcmu.iter().map(|&byte| mulaw_decode(byte)).collect();

        let mut to_g722 = Transcoder::new(Codec::Pcmu, Codec::G722).expect("pcmu->g722");
        let g722 = to_g722.transcode(&pcmu).expect("transcode");
        assert_eq!(g722.len(), 320);

        let mut to_pcmu = Transcoder::new(Codec::G722, Codec::Pcmu).expect("g722->pcmu");
        let back = to_pcmu.transcode(&g722).expect("transcode back");
        assert_eq!(back.len(), pcmu.len());
        let restored: Vec<i16> = back.iter().map(|&byte| mulaw_decode(byte)).collect();
        assert!(snr_db(&reference, &restored, 64) > 12.0);
    }

    #[test]
    fn transcoder_converts_pcmu_to_opus_and_back() {
        let input = tone(480, 8_000, 700.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let reference: Vec<i16> = pcmu.iter().map(|&byte| mulaw_decode(byte)).collect();

        let mut to_opus = Transcoder::new(Codec::Pcmu, Codec::Opus).expect("pcmu->opus");
        let mut to_pcmu = Transcoder::new(Codec::Opus, Codec::Pcmu).expect("opus->pcmu");
        let mut restored = Vec::new();
        for frame in pcmu.chunks(160) {
            let opus_payload = to_opus.transcode(frame).expect("transcode to opus");
            assert!(!opus_payload.is_empty());
            restored.extend_from_slice(&to_pcmu.transcode(&opus_payload).expect("transcode back"));
        }
        assert_eq!(restored.len(), pcmu.len());
        let restored: Vec<i16> = restored.iter().map(|&byte| mulaw_decode(byte)).collect();
        assert!(
            snr_db(&reference, &restored, 64) > 6.0,
            "Opus roundtrip correlation too low"
        );
    }

    #[test]
    fn resampler_keeps_frame_length_ratio() {
        let input = tone(160, 8_000, 400.0, 8_000.0);
        let mut up = Resampler::new(8_000, 16_000);
        let mut output = Vec::new();
        up.process(&input, &mut output);
        assert_eq!(output.len(), 320);

        let mut down = Resampler::new(16_000, 8_000);
        let mut downsampled = Vec::new();
        down.process(&output, &mut downsampled);
        assert_eq!(downsampled.len(), 160);
    }

    fn rtp_packet(payload_type: u8, sequence: u16, timestamp: u32, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, payload_type];
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&timestamp.to_be_bytes());
        packet.extend_from_slice(&[0x0A, 0x0B, 0x0C, 0x0D]);
        packet.extend_from_slice(payload);
        packet
    }

    #[test]
    fn rtp_transcoder_rewrites_payload_type_and_clock() {
        let input = tone(320, 8_000, 600.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let mut transcoder = RtpTranscoder::new(
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Opus, DEFAULT_OPUS_PAYLOAD_TYPE),
        )
        .expect("transcoder");

        let first = rtp_packet(0, 10, 1_000, &pcmu);
        let rewritten = transcoder.rewrite(&first).expect("rewrite");
        assert_eq!(rewritten[1] & 0x7F, DEFAULT_OPUS_PAYLOAD_TYPE);
        assert_eq!(&rewritten[2..4], &first[2..4]);
        assert_eq!(&rewritten[8..12], &first[8..12]);
        assert_eq!(
            u32::from_be_bytes([rewritten[4], rewritten[5], rewritten[6], rewritten[7]]),
            1_000
        );

        let second = rtp_packet(0, 11, 1_160, &pcmu);
        let rewritten = transcoder.rewrite(&second).expect("rewrite");
        assert_eq!(
            u32::from_be_bytes([rewritten[4], rewritten[5], rewritten[6], rewritten[7]]),
            1_960,
            "timestamps must be rescaled to the outbound clock"
        );
    }

    #[test]
    fn rtp_transcoder_forwards_dtmf_packets_untouched() {
        let mut transcoder = RtpTranscoder::new(
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Opus, DEFAULT_OPUS_PAYLOAD_TYPE),
        )
        .expect("transcoder");
        let events = rtp_packet(101, 42, 900, &[0x01, 0x0A, 0x00, 0xA0]);
        assert_eq!(transcoder.rewrite(&events).expect("rewrite"), events);
    }

    #[test]
    fn rtp_transcoder_rejects_truncated_header() {
        let mut transcoder = RtpTranscoder::new(
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Pcma, 8),
        )
        .expect("transcoder");
        assert!(transcoder.rewrite(&[0x80, 0x00, 0x01]).is_err());
    }

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let energy: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
        (energy / samples.len() as f64).sqrt()
    }

    #[test]
    fn conceal_repeats_last_g711_frame_with_decay() {
        let input = tone(160, 8_000, 500.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let mut transcoder = Transcoder::new(Codec::Pcmu, Codec::Pcma).expect("pcmu->pcma");
        let encoded = transcoder.transcode(&pcmu).expect("transcode");
        let concealed = transcoder.conceal().expect("conceal");
        assert_eq!(concealed.len(), encoded.len());
        let decoded: Vec<i16> = concealed.iter().map(|&byte| alaw_decode(byte)).collect();
        let reference: Vec<i16> = encoded.iter().map(|&byte| alaw_decode(byte)).collect();
        let ratio = rms(&decoded) / rms(&reference);
        assert!((ratio - 0.6).abs() < 0.1, "decay ratio {ratio}");
    }

    #[test]
    fn conceal_before_any_packet_emits_silence() {
        let mut transcoder = Transcoder::new(Codec::Pcmu, Codec::Pcma).expect("pcmu->pcma");
        let concealed = transcoder.conceal().expect("conceal");
        assert_eq!(concealed.len(), 160);
        assert!(concealed.iter().all(|&byte| alaw_decode(byte).abs() <= 8));
    }

    #[test]
    fn conceal_uses_opus_plc_and_produces_decodable_payload() {
        let input = tone(480, 8_000, 600.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let mut transcoder = Transcoder::new(Codec::Pcmu, Codec::Opus).expect("pcmu->opus");
        for frame in pcmu.chunks(160) {
            transcoder.transcode(frame).expect("transcode");
        }
        let payload = transcoder.conceal().expect("conceal");
        assert!(!payload.is_empty());
        let mut state = OpusState::new().expect("opus state");
        let mut pcm = Vec::new();
        state.decode(&payload, &mut pcm).expect("decode PLC");
        assert_eq!(pcm.len(), OPUS_FRAME_SAMPLES);
    }

    #[test]
    fn rtp_conceal_builds_header_for_lost_packet() {
        let input = tone(160, 8_000, 600.0, 9_000.0);
        let pcmu: Vec<u8> = input.iter().map(|&sample| mulaw_encode(sample)).collect();
        let mut transcoder = RtpTranscoder::new(
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Opus, DEFAULT_OPUS_PAYLOAD_TYPE),
        )
        .expect("transcoder");
        transcoder
            .rewrite(&rtp_packet(0, 1, 160, &pcmu))
            .expect("rewrite");
        let packet = transcoder.conceal(7, 480, 0x1122_3344).expect("conceal");
        assert_eq!(packet[1] & 0x7F, DEFAULT_OPUS_PAYLOAD_TYPE);
        assert_eq!(&packet[2..4], &7u16.to_be_bytes());
        assert_eq!(
            u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
            2_080,
            "concealment timestamps follow the outbound clock"
        );
        assert_eq!(
            u32::from_be_bytes([packet[8], packet[9], packet[10], packet[11]]),
            0x1122_3344
        );
        assert!(packet.len() > 12);
    }

    #[test]
    fn rtp_conceal_requires_transcoding() {
        let mut transcoder = RtpTranscoder::new(
            PayloadCodec::new(Codec::Pcmu, 0),
            PayloadCodec::new(Codec::Pcmu, 0),
        )
        .expect("transcoder");
        assert!(transcoder.conceal(1, 160, 7).is_none());
    }
}
