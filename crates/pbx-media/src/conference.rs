//! Conference bridge: N-way audio mixing plus a paced RTP conference room.
//!
//! `Mixer` is the sans-I/O core (per-participant frames, self-exclusion, mute,
//! gain, saturation and active-speaker detection). `ConferenceBridge` runs it
//! over RTP: participants send the room codec to one port and receive the sum
//! of the other participants every 20 ms.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::codec::{PayloadCodec, PcmDecoder, PcmEncoder};

/// Conference mixing frame length (20 ms at 8 kHz).
pub const CONFERENCE_FRAME_SAMPLES: usize = 160;
/// Conference mixing interval in milliseconds.
pub const CONFERENCE_FRAME_MS: u32 = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MixerConfig {
    pub frame_samples: usize,
    pub max_participants: usize,
}

impl Default for MixerConfig {
    fn default() -> Self {
        Self {
            frame_samples: CONFERENCE_FRAME_SAMPLES,
            max_participants: 32,
        }
    }
}

pub type ParticipantId = u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MixedFrame {
    pub participant: ParticipantId,
    pub pcm: Vec<i16>,
}

struct Participant {
    id: ParticipantId,
    frame: Vec<i16>,
    muted: bool,
    volume: f32,
    energy: f64,
}

/// Sans-I/O conference mixer.
pub struct Mixer {
    config: MixerConfig,
    next_id: ParticipantId,
    participants: Vec<Participant>,
}

impl Mixer {
    pub fn new(config: MixerConfig) -> Self {
        Self {
            config,
            next_id: 1,
            participants: Vec::new(),
        }
    }

    pub fn config(&self) -> MixerConfig {
        self.config
    }

    pub fn participant_count(&self) -> usize {
        self.participants.len()
    }

    pub fn participant_ids(&self) -> Vec<ParticipantId> {
        self.participants.iter().map(|entry| entry.id).collect()
    }

    /// Add a participant; `None` when the room is full.
    pub fn join(&mut self) -> Option<ParticipantId> {
        if self.participants.len() >= self.config.max_participants.max(1) {
            return None;
        }
        let id = self.next_id;
        self.next_id += 1;
        self.participants.push(Participant {
            id,
            frame: vec![0; self.config.frame_samples],
            muted: false,
            volume: 1.0,
            energy: 0.0,
        });
        Some(id)
    }

    pub fn leave(&mut self, id: ParticipantId) -> bool {
        let before = self.participants.len();
        self.participants.retain(|entry| entry.id != id);
        self.participants.len() != before
    }

    pub fn set_mute(&mut self, id: ParticipantId, muted: bool) -> bool {
        match self.participants.iter_mut().find(|entry| entry.id == id) {
            Some(participant) => {
                participant.muted = muted;
                true
            }
            None => false,
        }
    }

    pub fn set_volume(&mut self, id: ParticipantId, volume: f32) -> bool {
        match self.participants.iter_mut().find(|entry| entry.id == id) {
            Some(participant) => {
                participant.volume = volume.clamp(0.0, 4.0);
                true
            }
            None => false,
        }
    }

    /// Store the latest frame from a participant (pads or trims to frame size).
    pub fn push(&mut self, id: ParticipantId, pcm: &[i16]) -> bool {
        let frame_samples = self.config.frame_samples;
        let Some(participant) = self.participants.iter_mut().find(|entry| entry.id == id) else {
            return false;
        };
        participant.frame.clear();
        participant
            .frame
            .extend_from_slice(&pcm[..pcm.len().min(frame_samples)]);
        participant.frame.resize(frame_samples, 0);
        let energy: f64 = participant
            .frame
            .iter()
            .map(|&sample| (sample as f64) * (sample as f64))
            .sum();
        participant.energy = if frame_samples == 0 {
            0.0
        } else {
            (energy / frame_samples as f64).sqrt()
        };
        true
    }

    /// Mixed frame for every participant, excluding their own audio.
    pub fn mix(&self) -> Vec<MixedFrame> {
        let mut mixed = Vec::with_capacity(self.participants.len());
        for listener in &self.participants {
            let mut frame = vec![0i32; self.config.frame_samples];
            for speaker in &self.participants {
                if speaker.id == listener.id || speaker.muted {
                    continue;
                }
                for (target, &sample) in frame.iter_mut().zip(speaker.frame.iter()) {
                    *target += (sample as f32 * speaker.volume) as i32;
                }
            }
            mixed.push(MixedFrame {
                participant: listener.id,
                pcm: frame
                    .into_iter()
                    .map(|sample| sample.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
                    .collect(),
            });
        }
        mixed
    }

    /// Loudest unmuted participant, when any has signal.
    pub fn active_speaker(&self) -> Option<ParticipantId> {
        self.participants
            .iter()
            .filter(|entry| !entry.muted && entry.energy > 1.0)
            .max_by(|left, right| left.energy.total_cmp(&right.energy))
            .map(|entry| entry.id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeConfig {
    pub max_participants: usize,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            max_participants: 16,
        }
    }
}

struct BridgeParticipant {
    addr: SocketAddr,
    decoder: PcmDecoder,
    encoder: PcmEncoder,
    sequence: u16,
    timestamp: u32,
    ssrc: u32,
}

struct BridgeState {
    mixer: Mixer,
    by_addr: HashMap<SocketAddr, ParticipantId>,
    participants: HashMap<ParticipantId, BridgeParticipant>,
}

/// RTP conference room: everyone sends the room codec to one port and hears
/// the mix of the other participants.
pub struct ConferenceBridge {
    addr: SocketAddr,
    socket: Arc<UdpSocket>,
    state: Arc<Mutex<BridgeState>>,
    task: JoinHandle<()>,
}

impl ConferenceBridge {
    pub async fn bind(
        bind_ip: IpAddr,
        codec: PayloadCodec,
        config: BridgeConfig,
    ) -> std::io::Result<Self> {
        let socket = Arc::new(UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?);
        let addr = socket.local_addr()?;
        let state = Arc::new(Mutex::new(BridgeState {
            mixer: Mixer::new(MixerConfig {
                max_participants: config.max_participants,
                ..MixerConfig::default()
            }),
            by_addr: HashMap::new(),
            participants: HashMap::new(),
        }));
        let task = spawn_bridge(socket.clone(), state.clone(), codec);
        Ok(Self {
            addr,
            socket,
            state,
            task,
        })
    }

    /// Media address to advertise in SDP for this room.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn participant_count(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.participants.len())
            .unwrap_or(0)
    }

    pub fn active_speaker(&self) -> Option<ParticipantId> {
        self.state
            .lock()
            .ok()
            .and_then(|state| state.mixer.active_speaker())
    }

    pub fn mute(&self, id: ParticipantId, muted: bool) -> bool {
        self.state
            .lock()
            .map(|mut state| state.mixer.set_mute(id, muted))
            .unwrap_or(false)
    }

    pub fn stop(&self) {
        self.task.abort();
    }

    pub fn socket(&self) -> &Arc<UdpSocket> {
        &self.socket
    }
}

impl Drop for ConferenceBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn spawn_bridge(
    socket: Arc<UdpSocket>,
    state: Arc<Mutex<BridgeState>>,
    codec: PayloadCodec,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 2048];
        let mut interval =
            tokio::time::interval(std::time::Duration::from_millis(CONFERENCE_FRAME_MS as u64));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                received = socket.recv_from(&mut buffer) => {
                    let Ok((len, source)) = received else {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        continue;
                    };
                    handle_incoming(&state, codec, &buffer[..len], source);
                }
                _ = interval.tick() => {
                    mix_and_send(&socket, &state, codec).await;
                }
            }
        }
    })
}

fn handle_incoming(
    state: &Arc<Mutex<BridgeState>>,
    codec: PayloadCodec,
    packet: &[u8],
    source: SocketAddr,
) {
    if packet.len() < 12 || packet[1] & 0x7F != codec.payload_type {
        return;
    }
    let Ok(payload) = crate::codec::rtp_payload(packet) else {
        return;
    };
    let mut state = state.lock().expect("conference lock");
    let participant_id = match state.by_addr.get(&source).copied() {
        Some(id) => id,
        None => {
            let Some(id) = state.mixer.join() else {
                return;
            };
            let Ok(decoder) = PcmDecoder::new(codec.codec) else {
                state.mixer.leave(id);
                return;
            };
            let Ok(encoder) = PcmEncoder::new(codec.codec) else {
                state.mixer.leave(id);
                return;
            };
            state.participants.insert(
                id,
                BridgeParticipant {
                    addr: source,
                    decoder,
                    encoder,
                    sequence: fastrand::u16(..),
                    timestamp: fastrand::u32(..),
                    ssrc: fastrand::u32(..),
                },
            );
            state.by_addr.insert(source, id);
            id
        }
    };
    let pcm = {
        let Some(participant) = state.participants.get_mut(&participant_id) else {
            return;
        };
        participant.decoder.decode_8k(payload).ok()
    };
    if let Some(pcm) = pcm {
        state.mixer.push(participant_id, &pcm);
    }
}

async fn mix_and_send(
    socket: &Arc<UdpSocket>,
    state: &Arc<Mutex<BridgeState>>,
    codec: PayloadCodec,
) {
    let frames = {
        let mut state = state.lock().expect("conference lock");
        let frames = state.mixer.mix();
        let mut outbound = Vec::with_capacity(frames.len());
        for frame in frames {
            let Some(participant) = state.participants.get_mut(&frame.participant) else {
                continue;
            };
            let Ok(payload) = participant.encoder.encode(&frame.pcm) else {
                continue;
            };
            let mut packet = Vec::with_capacity(12 + payload.len());
            packet.push(0x80);
            packet.push(codec.payload_type & 0x7F);
            packet.extend_from_slice(&participant.sequence.to_be_bytes());
            packet.extend_from_slice(&participant.timestamp.to_be_bytes());
            packet.extend_from_slice(&participant.ssrc.to_be_bytes());
            packet.extend_from_slice(&payload);
            participant.sequence = participant.sequence.wrapping_add(1);
            participant.timestamp = participant
                .timestamp
                .wrapping_add(codec.codec.rtp_clock_rate() * CONFERENCE_FRAME_MS / 1_000);
            outbound.push((participant.addr, packet));
        }
        outbound
    };
    for (addr, packet) in frames {
        let _ = socket.send_to(&packet, addr).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixer() -> Mixer {
        Mixer::new(MixerConfig {
            frame_samples: 4,
            max_participants: 3,
        })
    }

    #[test]
    fn mixes_participants_without_echoing_themselves() {
        let mut mixer = mixer();
        let first = mixer.join().expect("first");
        let second = mixer.join().expect("second");
        let third = mixer.join().expect("third");
        mixer.push(first, &[1_000; 4]);
        mixer.push(second, &[2_000; 4]);
        mixer.push(third, &[3_000; 4]);

        let mixed = mixer.mix();
        assert_eq!(mixed.len(), 3);
        assert_eq!(mixed[0].participant, first);
        assert_eq!(mixed[0].pcm, vec![5_000; 4]);
        assert_eq!(mixed[1].pcm, vec![4_000; 4]);
        assert_eq!(mixed[2].pcm, vec![3_000; 4]);
    }

    #[test]
    fn saturates_loud_mixes_and_honours_mute() {
        let mut mixer = mixer();
        let first = mixer.join().expect("first");
        let second = mixer.join().expect("second");
        let third = mixer.join().expect("third");
        mixer.push(first, &[20_000; 4]);
        mixer.push(second, &[20_000; 4]);
        mixer.push(third, &[20_000; 4]);
        assert_eq!(
            mixer.mix()[0].pcm,
            vec![i16::MAX; 4],
            "40 000 sums clamp to i16::MAX"
        );
        assert!(mixer.set_mute(third, true));
        assert_eq!(mixer.mix()[0].pcm, vec![20_000; 4], "muted leg is silent");
    }

    #[test]
    fn limits_participants_and_frees_slots_on_leave() {
        let mut mixer = mixer();
        let first = mixer.join().expect("first");
        let _second = mixer.join().expect("second");
        let _third = mixer.join().expect("third");
        assert!(mixer.join().is_none(), "room is full");
        assert!(mixer.leave(first));
        assert!(mixer.join().is_some(), "slot freed after leave");
        assert_eq!(mixer.participant_count(), 3);
    }

    #[test]
    fn tracks_active_speaker_and_enforces_volume() {
        let mut mixer = mixer();
        let quiet = mixer.join().expect("quiet");
        let loud = mixer.join().expect("loud");
        mixer.push(quiet, &[100; 4]);
        mixer.push(loud, &[8_000; 4]);
        assert_eq!(mixer.active_speaker(), Some(loud));
        assert!(mixer.set_mute(loud, true));
        assert_eq!(mixer.active_speaker(), Some(quiet));
        assert!(mixer.set_volume(quiet, 0.5));
        let mixed = mixer.mix();
        let by_id: Vec<u16> = mixed.iter().map(|frame| frame.pcm[0] as u16).collect();
        assert_eq!(
            by_id,
            vec![0, 50],
            "quiet hears muted loud (silence); loud hears quiet at half gain"
        );
    }

    #[test]
    fn pads_and_trims_frames_to_the_mix_size() {
        let mut mixer = mixer();
        let id = mixer.join().expect("participant");
        mixer.push(id, &[7, 7]);
        let frames = mixer.mix();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].pcm.len(), 4, "padded to frame size");
        assert_eq!(frames[0].pcm, vec![0; 4], "own audio excluded");

        let other = mixer.join().expect("other");
        mixer.push(other, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(mixer.mix()[0].pcm, vec![1, 2, 3, 4]);
    }
}
