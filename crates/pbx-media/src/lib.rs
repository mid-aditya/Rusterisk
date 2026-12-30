use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

pub mod capture;
pub mod codec;
pub mod conference;
pub mod dtmf;
pub mod jitter;
pub mod playback;
pub mod recording;
pub mod rtcp;
pub mod sdp;
pub mod srtp;
pub mod stun;
pub mod turn;
pub mod webrtc;

pub use capture::{CaptureManager, CaptureSink};
use codec::{CodecError, PayloadCodec, PcmDecoder, PcmEncoder, Resampler, RtpTranscoder};
use dtmf::{duration_units, DtmfDigit, TelephoneEvent};
use jitter::{JitterBuffer, JitterConfig, JitterEvent};
use playback::PlaybackSource;
use recording::{Direction, RecordingSlot};
use srtp::{CryptoAttribute, SrtpContext, SrtpError};

#[derive(Default)]
struct DtmfSenderState {
    ssrc: Option<u32>,
    sequence: u16,
    timestamp: u32,
}

struct RelayStream {
    caller: Arc<UdpSocket>,
    callee: Arc<UdpSocket>,
    caller_task: JoinHandle<()>,
    callee_task: JoinHandle<()>,
    caller_peer: watch::Sender<Option<SocketAddr>>,
    callee_peer: watch::Sender<Option<SocketAddr>>,
    caller_rx_srtp: Arc<Mutex<Option<SrtpContext>>>,
    caller_tx_srtp: Arc<Mutex<Option<SrtpContext>>>,
    callee_rx_srtp: Arc<Mutex<Option<SrtpContext>>>,
    callee_tx_srtp: Arc<Mutex<Option<SrtpContext>>>,
    caller_crypto: Mutex<Option<CryptoAttribute>>,
    callee_crypto: Mutex<Option<CryptoAttribute>>,
    caller_transcoder: Arc<Mutex<Option<RtpTranscoder>>>,
    callee_transcoder: Arc<Mutex<Option<RtpTranscoder>>>,
    caller_dtmf: Mutex<Option<u8>>,
    callee_dtmf: Mutex<Option<u8>>,
    caller_dtmf_state: Arc<Mutex<DtmfSenderState>>,
    callee_dtmf_state: Arc<Mutex<DtmfSenderState>>,
    caller_jitter: Arc<Mutex<Option<JitterBuffer>>>,
    callee_jitter: Arc<Mutex<Option<JitterBuffer>>>,
    caller_playout: Mutex<Option<JoinHandle<()>>>,
    callee_playout: Mutex<Option<JoinHandle<()>>>,
    recording: Arc<Mutex<Option<RecordingSlot>>>,
    caller_tap: Arc<Mutex<Option<AudioTap>>>,
    callee_tap: Arc<Mutex<Option<AudioTap>>>,
    capture: Arc<Mutex<Option<CaptureSink>>>,
}

struct AudioTap {
    payload_type: u8,
    decoder: PcmDecoder,
    tx: mpsc::UnboundedSender<Vec<i16>>,
}

impl AudioTap {
    fn new(payload: PayloadCodec, tx: mpsc::UnboundedSender<Vec<i16>>) -> Option<Self> {
        let decoder = PcmDecoder::new(payload.codec).ok()?;
        Some(Self {
            payload_type: payload.payload_type,
            decoder,
            tx,
        })
    }

    fn push(&mut self, packet: &[u8]) {
        if packet.len() < 12 || packet[1] & 0x7F != self.payload_type {
            return;
        }
        let Ok(payload) = crate::codec::rtp_payload(packet) else {
            return;
        };
        let Ok(pcm) = self.decoder.decode_8k(payload) else {
            return;
        };
        let _ = self.tx.send(pcm);
    }
}

pub struct RtpRelay {
    streams: Vec<RelayStream>,
}

/// Handle to a running playback stream; dropping it leaves playback running,
/// so call [`PlaybackHandle::stop`] to interrupt (for example on DTMF).
pub struct PlaybackHandle {
    stop: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl PlaybackHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.task.abort();
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

/// Handle to a running call recording; [`RecordingHandle::stop`] finalises the
/// WAV file (the relay also finalises it if the stream is dropped).
pub struct RecordingHandle {
    slot: Arc<Mutex<Option<RecordingSlot>>>,
}

impl RecordingHandle {
    pub fn stop(&self) {
        let mut guard = self.slot.lock().expect("recording lock");
        if let Some(slot) = guard.take() {
            if let Err(error) = slot.finish() {
                tracing::warn!(error = %error, "failed to finalise recording");
            }
        }
    }

    pub fn is_active(&self) -> bool {
        self.slot
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }
}

impl RtpRelay {
    pub async fn bind(bind_ip: IpAddr) -> std::io::Result<Self> {
        Self::bind_streams(bind_ip, 1).await
    }

    pub async fn bind_streams(bind_ip: IpAddr, stream_count: usize) -> std::io::Result<Self> {
        Self::bind_streams_with_peer_learning(bind_ip, stream_count, true).await
    }

    /// Receive only from peers explicitly set for each leg. The caller is
    /// responsible for validating those addresses before setting them.
    pub async fn bind_pinned_streams(
        bind_ip: IpAddr,
        stream_count: usize,
    ) -> std::io::Result<Self> {
        Self::bind_streams_with_peer_learning(bind_ip, stream_count, false).await
    }

    async fn bind_streams_with_peer_learning(
        bind_ip: IpAddr,
        stream_count: usize,
        learn_peer: bool,
    ) -> std::io::Result<Self> {
        let stream_count = stream_count.max(1);
        let mut streams = Vec::with_capacity(stream_count);
        for _ in 0..stream_count {
            let caller_socket = Arc::new(UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?);
            let callee_socket = Arc::new(UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?);
            let (caller_peer, caller_rx) = watch::channel(None);
            let (callee_peer, callee_rx) = watch::channel(None);
            let caller_rx_srtp = Arc::new(Mutex::new(None));
            let caller_tx_srtp = Arc::new(Mutex::new(None));
            let callee_rx_srtp = Arc::new(Mutex::new(None));
            let callee_tx_srtp = Arc::new(Mutex::new(None));
            let caller_transcoder = Arc::new(Mutex::new(None));
            let callee_transcoder = Arc::new(Mutex::new(None));
            let caller_jitter = Arc::new(Mutex::new(None));
            let callee_jitter = Arc::new(Mutex::new(None));
            let recording = Arc::new(Mutex::new(None));
            let caller_tap = Arc::new(Mutex::new(None));
            let callee_tap = Arc::new(Mutex::new(None));
            let capture = Arc::new(Mutex::new(None));

            let caller_task = relay(
                caller_socket.clone(),
                callee_socket.clone(),
                caller_peer.clone(),
                caller_rx.clone(),
                callee_rx.clone(),
                caller_rx_srtp.clone(),
                callee_tx_srtp.clone(),
                caller_transcoder.clone(),
                caller_jitter.clone(),
                recording.clone(),
                caller_tap.clone(),
                capture.clone(),
                Direction::Caller,
                learn_peer,
            );
            let callee_task = relay(
                callee_socket.clone(),
                caller_socket.clone(),
                callee_peer.clone(),
                callee_rx,
                caller_rx,
                callee_rx_srtp.clone(),
                caller_tx_srtp.clone(),
                callee_transcoder.clone(),
                callee_jitter.clone(),
                recording.clone(),
                callee_tap.clone(),
                capture.clone(),
                Direction::Callee,
                learn_peer,
            );

            streams.push(RelayStream {
                caller: caller_socket,
                callee: callee_socket,
                caller_task,
                callee_task,
                caller_peer,
                callee_peer,
                caller_rx_srtp,
                caller_tx_srtp,
                callee_rx_srtp,
                callee_tx_srtp,
                caller_crypto: Mutex::new(None),
                callee_crypto: Mutex::new(None),
                caller_transcoder,
                callee_transcoder,
                caller_dtmf: Mutex::new(None),
                callee_dtmf: Mutex::new(None),
                caller_dtmf_state: Arc::new(Mutex::new(DtmfSenderState::default())),
                callee_dtmf_state: Arc::new(Mutex::new(DtmfSenderState::default())),
                caller_jitter,
                callee_jitter,
                caller_playout: Mutex::new(None),
                callee_playout: Mutex::new(None),
                recording,
                caller_tap,
                callee_tap,
                capture,
            });
        }
        Ok(Self { streams })
    }

    pub fn stream_count(&self) -> usize {
        self.streams.len()
    }

    pub fn caller_addr_at(
        &self,
        index: usize,
        advertise_ip: IpAddr,
    ) -> std::io::Result<SocketAddr> {
        let stream = self.streams.get(index).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "relay stream index")
        })?;
        Ok(SocketAddr::new(
            advertise_ip,
            stream.caller.local_addr()?.port(),
        ))
    }

    pub fn callee_addr_at(
        &self,
        index: usize,
        advertise_ip: IpAddr,
    ) -> std::io::Result<SocketAddr> {
        let stream = self.streams.get(index).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "relay stream index")
        })?;
        Ok(SocketAddr::new(
            advertise_ip,
            stream.callee.local_addr()?.port(),
        ))
    }

    pub fn caller_addr(&self, advertise_ip: IpAddr) -> std::io::Result<SocketAddr> {
        self.caller_addr_at(0, advertise_ip)
    }

    pub fn callee_addr(&self, advertise_ip: IpAddr) -> std::io::Result<SocketAddr> {
        self.callee_addr_at(0, advertise_ip)
    }

    pub fn set_peer_at(&self, index: usize, caller: bool, peer: SocketAddr) {
        let Some(stream) = self.streams.get(index) else {
            return;
        };
        let _ = if caller {
            stream.caller_peer.send(Some(peer))
        } else {
            stream.callee_peer.send(Some(peer))
        };
    }

    pub fn set_peer(&self, caller: bool, peer: SocketAddr) {
        self.set_peer_at(0, caller, peer);
    }

    pub fn peer_addr_at(&self, index: usize, caller: bool) -> Option<SocketAddr> {
        let stream = self.streams.get(index)?;
        if caller {
            *stream.caller_peer.borrow()
        } else {
            *stream.callee_peer.borrow()
        }
    }

    pub fn peer_addr(&self, caller: bool) -> Option<SocketAddr> {
        self.peer_addr_at(0, caller)
    }

    pub fn set_srtp_at(
        &self,
        index: usize,
        caller: Option<&CryptoAttribute>,
        callee: Option<&CryptoAttribute>,
    ) -> Result<(), SrtpError> {
        let Some(stream) = self.streams.get(index) else {
            return Ok(());
        };
        let caller_rx = caller.map(SrtpContext::from_sdes).transpose()?;
        let caller_tx = caller.map(SrtpContext::from_sdes).transpose()?;
        let callee_rx = callee.map(SrtpContext::from_sdes).transpose()?;
        let callee_tx = callee.map(SrtpContext::from_sdes).transpose()?;
        *stream.caller_rx_srtp.lock().expect("caller rx lock") = caller_rx;
        *stream.caller_tx_srtp.lock().expect("caller tx lock") = caller_tx;
        *stream.callee_rx_srtp.lock().expect("callee rx lock") = callee_rx;
        *stream.callee_tx_srtp.lock().expect("callee tx lock") = callee_tx;
        *stream.caller_crypto.lock().expect("caller crypto lock") = caller.cloned();
        *stream.callee_crypto.lock().expect("callee crypto lock") = callee.cloned();
        Ok(())
    }

    /// Configure independent sender and receiver keys on the two SDES legs.
    pub fn set_sdes_directions_at(
        &self,
        index: usize,
        caller_rx: &CryptoAttribute,
        caller_tx: &CryptoAttribute,
        callee_rx: &CryptoAttribute,
        callee_tx: &CryptoAttribute,
    ) -> Result<(), SrtpError> {
        let Some(stream) = self.streams.get(index) else {
            return Err(SrtpError::Invalid("relay stream index".into()));
        };
        let caller_rx = SrtpContext::from_sdes(caller_rx)?;
        let caller_tx = SrtpContext::from_sdes(caller_tx)?;
        let callee_rx = SrtpContext::from_sdes(callee_rx)?;
        let callee_tx = SrtpContext::from_sdes(callee_tx)?;
        *stream.caller_rx_srtp.lock().expect("caller rx lock") = Some(caller_rx);
        *stream.caller_tx_srtp.lock().expect("caller tx lock") = Some(caller_tx);
        *stream.callee_rx_srtp.lock().expect("callee rx lock") = Some(callee_rx);
        *stream.callee_tx_srtp.lock().expect("callee tx lock") = Some(callee_tx);
        Ok(())
    }

    pub fn set_srtp(
        &self,
        caller: Option<&CryptoAttribute>,
        callee: Option<&CryptoAttribute>,
    ) -> Result<(), SrtpError> {
        self.set_srtp_at(0, caller, callee)
    }

    /// Configure per-leg negotiation so the relay transcodes between codecs.
    ///
    /// Passing `None` for either leg leaves the stream as pure RTP forwarding.
    pub fn set_codecs_at(
        &self,
        index: usize,
        caller: Option<PayloadCodec>,
        callee: Option<PayloadCodec>,
    ) -> Result<(), CodecError> {
        let Some(stream) = self.streams.get(index) else {
            return Ok(());
        };
        let (caller_to_callee, callee_to_caller) = match (caller, callee) {
            (Some(caller), Some(callee)) if caller != callee => (
                Some(RtpTranscoder::new(caller, callee)?),
                Some(RtpTranscoder::new(callee, caller)?),
            ),
            _ => (None, None),
        };
        *stream
            .caller_transcoder
            .lock()
            .expect("caller transcoder lock") = caller_to_callee;
        *stream
            .callee_transcoder
            .lock()
            .expect("callee transcoder lock") = callee_to_caller;
        Ok(())
    }

    pub fn set_codecs(
        &self,
        caller: Option<PayloadCodec>,
        callee: Option<PayloadCodec>,
    ) -> Result<(), CodecError> {
        self.set_codecs_at(0, caller, callee)
    }

    /// Register the telephone-event payload type negotiated on each leg.
    ///
    /// DTMF packets already flowing through the relay get their payload type
    /// rewritten; nothing is injected until [`RtpRelay::send_dtmf_at`] is used.
    pub fn set_dtmf_at(&self, index: usize, caller: Option<u8>, callee: Option<u8>) {
        let Some(stream) = self.streams.get(index) else {
            return;
        };
        *stream.caller_dtmf.lock().expect("caller DTMF lock") = caller;
        *stream.callee_dtmf.lock().expect("callee DTMF lock") = callee;
        if let Some(transcoder) = stream
            .caller_transcoder
            .lock()
            .expect("caller transcoder lock")
            .as_mut()
        {
            transcoder.set_dtmf(caller, callee);
        }
        if let Some(transcoder) = stream
            .callee_transcoder
            .lock()
            .expect("callee transcoder lock")
            .as_mut()
        {
            transcoder.set_dtmf(callee, caller);
        }
    }

    /// Send a DTMF digit toward one leg as RFC 4733 telephone-events.
    ///
    /// Returns `false` when that leg did not negotiate a telephone-event
    /// payload type or its media address is still unknown.
    pub fn send_dtmf_at(
        &self,
        index: usize,
        to_caller: bool,
        digit: DtmfDigit,
        duration_ms: u32,
    ) -> bool {
        let Some(stream) = self.streams.get(index) else {
            return false;
        };
        let payload_type = if to_caller {
            *stream.caller_dtmf.lock().expect("caller DTMF lock")
        } else {
            *stream.callee_dtmf.lock().expect("callee DTMF lock")
        };
        let Some(payload_type) = payload_type else {
            return false;
        };
        let peer = if to_caller {
            *stream.caller_peer.borrow()
        } else {
            *stream.callee_peer.borrow()
        };
        let Some(peer) = peer else {
            return false;
        };
        let socket = if to_caller {
            stream.caller.clone()
        } else {
            stream.callee.clone()
        };
        let srtp = if to_caller {
            stream.caller_tx_srtp.clone()
        } else {
            stream.callee_tx_srtp.clone()
        };
        let state = if to_caller {
            stream.caller_dtmf_state.clone()
        } else {
            stream.callee_dtmf_state.clone()
        };
        let duration_ms = duration_ms.clamp(60, 5_000);
        tokio::spawn(async move {
            let (mut sequence, mut timestamp, ssrc) = {
                let mut guard = state.lock().expect("DTMF state lock");
                let ssrc = *guard.ssrc.get_or_insert_with(|| fastrand::u32(..));
                (guard.sequence, guard.timestamp, ssrc)
            };
            let packets = (duration_ms / 20).max(3);
            for step in 1..=packets {
                let elapsed = step * 20;
                let event = if step == packets {
                    TelephoneEvent::end(digit, duration_units(elapsed))
                } else {
                    TelephoneEvent::new(digit, duration_units(elapsed))
                };
                let mut packet = Vec::with_capacity(16);
                packet.push(0x80);
                packet.push(payload_type & 0x7F);
                packet.extend_from_slice(&sequence.to_be_bytes());
                packet.extend_from_slice(&timestamp.to_be_bytes());
                packet.extend_from_slice(&ssrc.to_be_bytes());
                packet.extend_from_slice(&event.encode());
                sequence = sequence.wrapping_add(1);
                timestamp = timestamp.wrapping_add(160);
                let outbound = {
                    let mut guard = srtp.lock().expect("DTMF SRTP lock");
                    match guard.as_mut() {
                        Some(context) => match context.protect_rtp(&packet) {
                            Ok(protected) => protected,
                            Err(error) => {
                                tracing::debug!(error = %error, "DTMF SRTP protect failed");
                                continue;
                            }
                        },
                        None => packet,
                    }
                };
                if let Err(error) = socket.send_to(&outbound, peer).await {
                    tracing::debug!(error = %error, %peer, "DTMF send failed");
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let mut guard = state.lock().expect("DTMF state lock");
            guard.sequence = sequence;
            guard.timestamp = timestamp;
        });
        true
    }

    pub fn send_dtmf(&self, to_caller: bool, digit: DtmfDigit, duration_ms: u32) -> bool {
        self.send_dtmf_at(0, to_caller, digit, duration_ms)
    }

    /// Stream a playlist toward one leg as RTP, paced at 20 ms.
    ///
    /// The audio is encoded into `payload`'s codec, resampled from the clip's
    /// 8 kHz PCM when needed, and protected with the leg's SRTP keys. Returns
    /// `None` when the stream index or the leg's media address is unknown.
    pub fn play_at(
        &self,
        index: usize,
        to_caller: bool,
        mut source: PlaybackSource,
        payload: PayloadCodec,
    ) -> Option<PlaybackHandle> {
        let stream = self.streams.get(index)?;
        let peer = if to_caller {
            *stream.caller_peer.borrow()
        } else {
            *stream.callee_peer.borrow()
        }?;
        let socket = if to_caller {
            stream.caller.clone()
        } else {
            stream.callee.clone()
        };
        let srtp = if to_caller {
            stream.caller_tx_srtp.clone()
        } else {
            stream.callee_tx_srtp.clone()
        };
        let mut encoder = PcmEncoder::new(payload.codec).ok()?;
        let mut resampler = Resampler::new(8_000, payload.codec.pcm_sample_rate());
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let timestamp_step = payload.codec.rtp_clock_rate() * playback::FRAME_MS / 1_000;
        let task = tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(std::time::Duration::from_millis(playback::FRAME_MS as u64));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let ssrc = fastrand::u32(..);
            let mut sequence: u16 = fastrand::u16(..);
            let mut timestamp: u32 = fastrand::u32(..);
            let mut resampled = Vec::new();
            loop {
                if stop_flag.load(Ordering::Relaxed) {
                    break;
                }
                let Some(frame) = source.next_frame() else {
                    break;
                };
                let pcm = if payload.codec.pcm_sample_rate() == 8_000 {
                    frame
                } else {
                    resampled.clear();
                    resampler.process(&frame, &mut resampled);
                    resampled.clone()
                };
                let encoded = match encoder.encode(&pcm) {
                    Ok(encoded) => encoded,
                    Err(error) => {
                        tracing::debug!(error = %error, "playback encode failed");
                        break;
                    }
                };
                let mut packet = Vec::with_capacity(12 + encoded.len());
                packet.push(0x80);
                packet.push(payload.payload_type & 0x7F);
                packet.extend_from_slice(&sequence.to_be_bytes());
                packet.extend_from_slice(&timestamp.to_be_bytes());
                packet.extend_from_slice(&ssrc.to_be_bytes());
                packet.extend_from_slice(&encoded);
                sequence = sequence.wrapping_add(1);
                timestamp = timestamp.wrapping_add(timestamp_step);
                let outbound = {
                    let mut guard = srtp.lock().expect("playback SRTP lock");
                    match guard.as_mut() {
                        Some(context) => match context.protect_rtp(&packet) {
                            Ok(protected) => protected,
                            Err(error) => {
                                tracing::debug!(error = %error, "playback SRTP protect failed");
                                continue;
                            }
                        },
                        None => packet,
                    }
                };
                if let Err(error) = socket.send_to(&outbound, peer).await {
                    tracing::debug!(error = %error, %peer, "playback send failed");
                    break;
                }
                interval.tick().await;
            }
        });
        Some(PlaybackHandle { stop, task })
    }

    pub fn play(
        &self,
        to_caller: bool,
        source: PlaybackSource,
        payload: PayloadCodec,
    ) -> Option<PlaybackHandle> {
        self.play_at(0, to_caller, source, payload)
    }

    /// Start recording both legs of a stream into `path`.
    ///
    /// `caller`/`callee` are the payload types negotiated for each leg; media
    /// payloads are decoded to 8 kHz and written as mono (mixed) or stereo
    /// (caller left, callee right). Returns `None` when the stream is unknown
    /// or the file cannot be created.
    pub fn record_at(
        &self,
        index: usize,
        path: impl AsRef<std::path::Path>,
        mode: recording::RecordingMode,
        caller: PayloadCodec,
        callee: PayloadCodec,
    ) -> Option<RecordingHandle> {
        let stream = self.streams.get(index)?;
        let slot = RecordingSlot::create(path, mode, caller, callee).ok()?;
        let mut guard = stream.recording.lock().expect("recording lock");
        if let Some(previous) = guard.take() {
            let _ = previous.finish();
        }
        *guard = Some(slot);
        drop(guard);
        Some(RecordingHandle {
            slot: stream.recording.clone(),
        })
    }

    pub fn record(
        &self,
        path: impl AsRef<std::path::Path>,
        mode: recording::RecordingMode,
        caller: PayloadCodec,
        callee: PayloadCodec,
    ) -> Option<RecordingHandle> {
        self.record_at(0, path, mode, caller, callee)
    }

    /// Tap decoded 8 kHz PCM from one direction of a stream (for STT/AI).
    pub fn tap_at(
        &self,
        index: usize,
        direction: Direction,
        payload: PayloadCodec,
    ) -> Option<mpsc::UnboundedReceiver<Vec<i16>>> {
        let stream = self.streams.get(index)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let tap = AudioTap::new(payload, tx)?;
        let slot = match direction {
            Direction::Caller => &stream.caller_tap,
            Direction::Callee => &stream.callee_tap,
        };
        *slot.lock().expect("tap lock") = Some(tap);
        Some(rx)
    }

    pub fn clear_tap_at(&self, index: usize, direction: Direction) {
        let Some(stream) = self.streams.get(index) else {
            return;
        };
        let slot = match direction {
            Direction::Caller => &stream.caller_tap,
            Direction::Callee => &stream.callee_tap,
        };
        *slot.lock().expect("tap lock") = None;
    }

    /// Attach a per-call pcap sink to one stream (captures both directions).
    pub fn set_capture_at(&self, index: usize, sink: CaptureSink) {
        let Some(stream) = self.streams.get(index) else {
            return;
        };
        *stream.capture.lock().expect("capture lock") = Some(sink);
    }

    pub fn set_capture(&self, sink: CaptureSink) {
        self.set_capture_at(0, sink);
    }

    pub fn clear_capture_at(&self, index: usize) {
        let Some(stream) = self.streams.get(index) else {
            return;
        };
        *stream.capture.lock().expect("capture lock") = None;
    }

    pub fn caller_crypto_at(&self, index: usize) -> Option<CryptoAttribute> {
        self.streams
            .get(index)?
            .caller_crypto
            .lock()
            .expect("caller crypto lock")
            .clone()
    }

    pub fn callee_crypto_at(&self, index: usize) -> Option<CryptoAttribute> {
        self.streams
            .get(index)?
            .callee_crypto
            .lock()
            .expect("callee crypto lock")
            .clone()
    }

    pub fn caller_crypto(&self) -> Option<CryptoAttribute> {
        self.caller_crypto_at(0)
    }

    pub fn callee_crypto(&self) -> Option<CryptoAttribute> {
        self.callee_crypto_at(0)
    }

    /// Enable adaptive jitter buffering on both directions of a stream.
    ///
    /// RTP is then released by a `packet_ms` playout task in sequence order;
    /// gaps are concealed through the active transcoder. RTCP keeps flowing
    /// immediately and nothing is buffered while jitter is disabled.
    pub fn set_jitter_at(&self, index: usize, config: JitterConfig) -> bool {
        let Some(stream) = self.streams.get(index) else {
            return false;
        };
        *stream.caller_jitter.lock().expect("caller jitter lock") = Some(JitterBuffer::new(config));
        *stream.callee_jitter.lock().expect("callee jitter lock") = Some(JitterBuffer::new(config));
        if let Some(slot) = stream
            .caller_playout
            .lock()
            .expect("caller playout lock")
            .as_mut()
        {
            if !slot.is_finished() {
                return true;
            }
        }
        let caller = playout(
            stream.caller_jitter.clone(),
            stream.caller_transcoder.clone(),
            stream.callee_tx_srtp.clone(),
            stream.callee.clone(),
            stream.callee_peer.subscribe(),
            config,
        );
        let callee = playout(
            stream.callee_jitter.clone(),
            stream.callee_transcoder.clone(),
            stream.caller_tx_srtp.clone(),
            stream.caller.clone(),
            stream.caller_peer.subscribe(),
            config,
        );
        *stream.caller_playout.lock().expect("caller playout lock") = Some(caller);
        *stream.callee_playout.lock().expect("callee playout lock") = Some(callee);
        true
    }

    pub fn set_jitter(&self, config: JitterConfig) -> bool {
        self.set_jitter_at(0, config)
    }
}

impl Drop for RtpRelay {
    fn drop(&mut self) {
        for stream in &self.streams {
            stream.caller_task.abort();
            stream.callee_task.abort();
            if let Some(task) = stream
                .caller_playout
                .lock()
                .expect("caller playout lock")
                .as_ref()
            {
                task.abort();
            }
            if let Some(task) = stream
                .callee_playout
                .lock()
                .expect("callee playout lock")
                .as_ref()
            {
                task.abort();
            }
            if let Some(slot) = stream.recording.lock().expect("recording lock").take() {
                if let Err(error) = slot.finish() {
                    tracing::warn!(error = %error, "failed to finalise recording");
                }
            }
        }
    }
}

fn looks_like_rtp(packet: &[u8]) -> bool {
    packet.len() >= 12 && (packet[0] >> 6) == 2
}

fn relay(
    incoming: Arc<UdpSocket>,
    outgoing: Arc<UdpSocket>,
    own_peer: watch::Sender<Option<SocketAddr>>,
    mut own_peer_rx: watch::Receiver<Option<SocketAddr>>,
    mut destination: watch::Receiver<Option<SocketAddr>>,
    incoming_srtp: Arc<Mutex<Option<SrtpContext>>>,
    outgoing_srtp: Arc<Mutex<Option<SrtpContext>>>,
    transcoder: Arc<Mutex<Option<RtpTranscoder>>>,
    jitter: Arc<Mutex<Option<JitterBuffer>>>,
    recording: Arc<Mutex<Option<RecordingSlot>>>,
    tap: Arc<Mutex<Option<AudioTap>>>,
    capture: Arc<Mutex<Option<CaptureSink>>>,
    direction: Direction,
    learn_peer: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = vec![0u8; 2048];
        loop {
            let (len, source) = match incoming.recv_from(&mut buf).await {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(error = %error, "RTP relay recv failed");
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    continue;
                }
            };
            let expected = *own_peer_rx.borrow_and_update();
            if !learn_peer && expected != Some(source) {
                continue;
            }
            let packet = &buf[..len];
            if crate::stun::is_stun_packet(packet) {
                if let Some(response) = crate::stun::binding_response(packet, source) {
                    let _ = incoming.send_to(&response, source).await;
                }
                continue;
            }
            if expected != Some(source) {
                if !looks_like_rtp(packet) {
                    continue;
                }
                let _ = own_peer.send(Some(source));
            }
            let rtcp = rtcp::looks_like_rtcp(packet);
            let decrypted = {
                let mut guard = incoming_srtp.lock().expect("incoming SRTP lock");
                match guard.as_mut() {
                    Some(context) => {
                        let result = if rtcp {
                            context.unprotect_rtcp(packet)
                        } else {
                            context.unprotect_rtp(packet)
                        };
                        match result {
                            Ok(plain) => plain,
                            Err(error) => {
                                tracing::debug!(error = %error, %source, "SRTP unprotect failed");
                                continue;
                            }
                        }
                    }
                    None => packet.to_vec(),
                }
            };
            if !rtcp && looks_like_rtp(&decrypted) {
                let mut guard = recording.lock().expect("recording lock");
                if let Some(slot) = guard.as_mut() {
                    if let Err(error) = slot.push(direction, &decrypted) {
                        tracing::debug!(error = %error, "recording push failed");
                    }
                }
            }
            if !rtcp && looks_like_rtp(&decrypted) {
                let mut guard = tap.lock().expect("tap lock");
                if let Some(active) = guard.as_mut() {
                    active.push(&decrypted);
                }
            }
            if let Some(sink) = capture.lock().expect("capture lock").as_ref() {
                let local = incoming.local_addr().unwrap_or(source);
                sink.record_rtp(source, local, &decrypted);
            }
            if !rtcp && looks_like_rtp(&decrypted) {
                let mut guard = jitter.lock().expect("RTP jitter lock");
                if let Some(buffer) = guard.as_mut() {
                    let sequence = u16::from_be_bytes([decrypted[2], decrypted[3]]);
                    let timestamp = u32::from_be_bytes([
                        decrypted[4],
                        decrypted[5],
                        decrypted[6],
                        decrypted[7],
                    ]);
                    buffer.push(sequence, timestamp, decrypted, Instant::now());
                    continue;
                }
            }
            let Some(destination) = *destination.borrow_and_update() else {
                continue;
            };
            let media = {
                let mut guard = transcoder.lock().expect("RTP transcoder lock");
                match guard.as_mut() {
                    Some(active) if !rtcp => match active.rewrite(&decrypted) {
                        Ok(packet) => packet,
                        Err(error) => {
                            tracing::debug!(error = %error, %source, "RTP transcode failed");
                            continue;
                        }
                    },
                    _ => decrypted,
                }
            };
            let outbound = {
                let mut guard = outgoing_srtp.lock().expect("outgoing SRTP lock");
                match guard.as_mut() {
                    Some(context) => {
                        let result = if rtcp {
                            context.protect_rtcp(&media)
                        } else {
                            context.protect_rtp(&media)
                        };
                        match result {
                            Ok(protected) => protected,
                            Err(error) => {
                                tracing::debug!(error = %error, "SRTP protect failed");
                                continue;
                            }
                        }
                    }
                    None => media,
                }
            };
            if let Err(error) = outgoing.send_to(&outbound, destination).await {
                tracing::debug!(error = %error, %destination, "RTP relay send failed");
            }
        }
    })
}

fn playout(
    jitter: Arc<Mutex<Option<JitterBuffer>>>,
    transcoder: Arc<Mutex<Option<RtpTranscoder>>>,
    outgoing_srtp: Arc<Mutex<Option<SrtpContext>>>,
    socket: Arc<UdpSocket>,
    mut destination: watch::Receiver<Option<SocketAddr>>,
    config: JitterConfig,
) -> JoinHandle<()> {
    let packet_ms = config.packet_ms.max(1) as u64;
    let samples_per_packet = config.clock_rate * config.packet_ms.max(1) / 1_000;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(packet_ms));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_timestamp: Option<u32> = None;
        let mut last_ssrc: Option<u32> = None;
        loop {
            interval.tick().await;
            let events = {
                let mut guard = jitter.lock().expect("RTP jitter lock");
                match guard.as_mut() {
                    Some(buffer) => buffer.pop_due(Instant::now(), 8),
                    None => continue,
                }
            };
            if events.is_empty() {
                continue;
            }
            let Some(peer) = *destination.borrow_and_update() else {
                continue;
            };
            for event in events {
                let packet = match event {
                    JitterEvent::Packet(packet) => {
                        if packet.payload.len() >= 12 {
                            last_timestamp = Some(u32::from_be_bytes([
                                packet.payload[4],
                                packet.payload[5],
                                packet.payload[6],
                                packet.payload[7],
                            ]));
                            last_ssrc = Some(u32::from_be_bytes([
                                packet.payload[8],
                                packet.payload[9],
                                packet.payload[10],
                                packet.payload[11],
                            ]));
                        }
                        let mut guard = transcoder.lock().expect("RTP transcoder lock");
                        match guard.as_mut() {
                            Some(active) => match active.rewrite(&packet.payload) {
                                Ok(packet) => packet,
                                Err(error) => {
                                    tracing::debug!(error = %error, "RTP transcode failed");
                                    continue;
                                }
                            },
                            None => packet.payload,
                        }
                    }
                    JitterEvent::Lost { sequence } => {
                        let (Some(timestamp), Some(ssrc)) = (last_timestamp, last_ssrc) else {
                            continue;
                        };
                        let timestamp = timestamp.wrapping_add(samples_per_packet);
                        let mut guard = transcoder.lock().expect("RTP transcoder lock");
                        match guard
                            .as_mut()
                            .and_then(|active| active.conceal(sequence, timestamp, ssrc))
                        {
                            Some(packet) => packet,
                            None => continue,
                        }
                    }
                };
                let outbound = {
                    let mut guard = outgoing_srtp.lock().expect("outgoing SRTP lock");
                    match guard.as_mut() {
                        Some(context) => match context.protect_rtp(&packet) {
                            Ok(protected) => protected,
                            Err(error) => {
                                tracing::debug!(error = %error, "SRTP protect failed");
                                continue;
                            }
                        },
                        None => packet,
                    }
                };
                if let Err(error) = socket.send_to(&outbound, peer).await {
                    tracing::debug!(error = %error, %peer, "RTP playout send failed");
                }
            }
        }
    })
}

/// Rewrite the first SDP audio media line and its session-level connection IP.
pub fn sdp_audio_addr(body: &[u8]) -> Option<SocketAddr> {
    let text = std::str::from_utf8(body).ok()?;
    let mut session_connection = None;
    let mut audio_connection = None;
    let mut audio_port = None;
    let mut in_audio = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio ");
            if in_audio {
                audio_port = line
                    .strip_prefix("m=audio ")?
                    .split_whitespace()
                    .next()?
                    .parse::<u16>()
                    .ok();
            }
        } else if let Some(value) = line
            .strip_prefix("c=IN IP4 ")
            .or_else(|| line.strip_prefix("c=IN IP6 "))
        {
            let ip = value.parse::<IpAddr>().ok()?;
            if in_audio {
                audio_connection = Some(ip);
            } else if session_connection.is_none() {
                session_connection = Some(ip);
            }
        }
    }
    Some(SocketAddr::new(
        audio_connection.or(session_connection)?,
        audio_port?,
    ))
}

pub fn rewrite_sdp(body: &[u8], advertise_ip: IpAddr, relay_addr: SocketAddr) -> Option<Vec<u8>> {
    let text = std::str::from_utf8(body).ok()?;
    let mut found_audio = false;
    let mut found_connection = false;
    let mut in_audio = false;
    let mut lines = Vec::new();

    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with("m=") {
            in_audio = line.starts_with("m=audio ");
            if in_audio && !found_audio {
                let mut fields = line.split_whitespace();
                let media = fields.next()?;
                let _port = fields.next()?;
                let rest = fields.collect::<Vec<_>>().join(" ");
                lines.push(format!("{media} {} {rest}", relay_addr.port()));
                found_audio = true;
                continue;
            }
        }
        if (line.starts_with("c=IN IP4 ") || line.starts_with("c=IN IP6 "))
            && (!found_audio || in_audio)
        {
            let family = if advertise_ip.is_ipv4() { "IP4" } else { "IP6" };
            lines.push(format!("c=IN {family} {advertise_ip}"));
            found_connection = true;
        } else {
            lines.push(line.to_string());
        }
    }

    if !found_audio {
        return None;
    }
    if !found_connection {
        let family = if advertise_ip.is_ipv4() { "IP4" } else { "IP6" };
        if let Some(pos) = lines.iter().position(|line| line.starts_with("m=audio ")) {
            lines.insert(pos, format!("c=IN {family} {advertise_ip}"));
        }
    }

    Some(lines.join("\r\n").into_bytes())
}

/// Validate that an SDP body contains the required elements for audio.
/// Returns Ok(()) if valid, Err with description if invalid.
pub fn validate_sdp(body: &str) -> Result<(), String> {
    let mut has_version = false;
    let mut has_origin = false;
    let mut has_session_name = false;
    let mut has_timing = false;
    let mut has_audio = false;

    for line in body.lines() {
        let line = line.trim();
        if line.starts_with("v=") {
            has_version = true;
        } else if line.starts_with("o=") {
            has_origin = true;
        } else if line.starts_with("s=") {
            has_session_name = true;
        } else if line.starts_with("t=") {
            has_timing = true;
        } else if line.starts_with("m=audio ") {
            has_audio = true;
        }
    }

    if !has_version {
        return Err("missing version line (v=)".to_string());
    }
    if !has_origin {
        return Err("missing origin line (o=)".to_string());
    }
    if !has_session_name {
        return Err("missing session name (s=)".to_string());
    }
    if !has_timing {
        return Err("missing timing line (t=)".to_string());
    }
    if !has_audio {
        return Err("missing audio media line (m=audio)".to_string());
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{rewrite_sdp, sdp_audio_addr, RtpRelay};
    use crate::srtp::{CryptoAttribute, SrtpContext, SrtpCryptoSuite};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tokio::net::UdpSocket;
    use tokio::time::{timeout, Duration};

    #[test]
    fn rewrites_audio_port_and_session_connection() {
        let sdp = b"v=0\r\no=- 1 1 IN IP4 192.0.2.10\r\ns=-\r\nc=IN IP4 192.0.2.10\r\nt=0 0\r\nm=audio 4000 RTP/AVP 0 8\r\n";
        let relay = SocketAddr::from(([127, 0, 0, 1], 40000));
        let result =
            rewrite_sdp(sdp, IpAddr::V4(Ipv4Addr::LOCALHOST), relay).expect("valid audio SDP");
        let result = String::from_utf8(result).expect("UTF-8 SDP");
        assert!(result.contains("c=IN IP4 127.0.0.1"));
        assert!(result.contains("m=audio 40000 RTP/AVP 0 8"));
    }

    #[tokio::test]
    async fn multi_stream_relay_forwards_each_media_stream_independently() {
        let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller audio");
        let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee audio");
        let caller_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller video");
        let callee_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee video");
        let relay = RtpRelay::bind_streams(IpAddr::V4(Ipv4Addr::LOCALHOST), 2)
            .await
            .expect("relay");
        assert_eq!(relay.stream_count(), 2);
        relay.set_peer_at(0, true, caller_audio.local_addr().expect("addr"));
        relay.set_peer_at(0, false, callee_audio.local_addr().expect("addr"));
        relay.set_peer_at(1, true, caller_video.local_addr().expect("addr"));
        relay.set_peer_at(1, false, callee_video.local_addr().expect("addr"));

        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let audio_to_callee = relay.caller_addr_at(0, ip).expect("audio caller addr");
        let video_to_callee = relay.caller_addr_at(1, ip).expect("video caller addr");
        assert_ne!(audio_to_callee, video_to_callee);

        caller_audio
            .send_to(b"audio", audio_to_callee)
            .await
            .expect("send audio");
        caller_video
            .send_to(b"video", video_to_callee)
            .await
            .expect("send video");

        let mut buffer = [0u8; 64];
        let (len, _) = timeout(Duration::from_secs(1), callee_audio.recv_from(&mut buffer))
            .await
            .expect("audio timeout")
            .expect("audio recv");
        assert_eq!(&buffer[..len], b"audio");
        let (len, _) = timeout(Duration::from_secs(1), callee_video.recv_from(&mut buffer))
            .await
            .expect("video timeout")
            .expect("video recv");
        assert_eq!(&buffer[..len], b"video");

        let audio_to_caller = relay.callee_addr_at(0, ip).expect("audio callee addr");
        let video_to_caller = relay.callee_addr_at(1, ip).expect("video callee addr");
        callee_audio
            .send_to(b"audio-back", audio_to_caller)
            .await
            .expect("send audio back");
        callee_video
            .send_to(b"video-back", video_to_caller)
            .await
            .expect("send video back");
        let (len, _) = timeout(Duration::from_secs(1), caller_audio.recv_from(&mut buffer))
            .await
            .expect("caller audio timeout")
            .expect("caller audio recv");
        assert_eq!(&buffer[..len], b"audio-back");
        let (len, _) = timeout(Duration::from_secs(1), caller_video.recv_from(&mut buffer))
            .await
            .expect("caller video timeout")
            .expect("caller video recv");
        assert_eq!(&buffer[..len], b"video-back");
    }

    #[tokio::test]
    async fn caller_audio_tap_decodes_pcmu_to_8k_pcm() {
        use crate::codec::{mulaw_encode, Codec, PayloadCodec};
        use crate::recording::Direction;

        let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay");
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        relay.set_peer(true, caller.local_addr().expect("caller addr"));
        relay.set_peer(false, callee.local_addr().expect("callee addr"));
        let mut tap = relay
            .tap_at(0, Direction::Caller, PayloadCodec::new(Codec::Pcmu, 0))
            .expect("tap");

        let mut packet = vec![
            0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0xa0, 0x11, 0x22, 0x33, 0x44,
        ];
        packet.extend((0..160).map(|_| mulaw_encode(1_000)));
        caller
            .send_to(&packet, relay.caller_addr(ip).expect("caller relay addr"))
            .await
            .expect("send caller RTP");

        let pcm = timeout(Duration::from_secs(1), tap.recv())
            .await
            .expect("tap timeout")
            .expect("tap pcm");
        assert_eq!(pcm.len(), 160);
        assert!(pcm.iter().all(|&sample| (sample - 1_000).abs() < 300));

        let mut buffer = [0u8; 512];
        let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
            .await
            .expect("forward timeout")
            .expect("forward recv");
        assert_eq!(&buffer[..len], &packet[..]);
    }

    #[tokio::test]
    async fn relay_capture_writes_bidirectional_rtp_to_per_call_pcap() {
        use crate::capture::CaptureManager;
        use crate::codec::mulaw_encode;
        use std::sync::Arc;
        use std::time::{SystemTime, UNIX_EPOCH};

        let dir = std::env::temp_dir().join(format!(
            "rusterisk-relay-capture-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let capture = Arc::new(CaptureManager::new(&dir, false, true).expect("capture"));
        let sink = capture.sink("call-relay-capture");
        let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay");
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        relay.set_peer(true, caller.local_addr().expect("caller addr"));
        relay.set_peer(false, callee.local_addr().expect("callee addr"));
        relay.set_capture(sink);

        let mut caller_rtp = vec![0x80, 0x00, 0x00, 0x01, 0, 0, 0, 160, 0x11, 0x22, 0x33, 0x44];
        caller_rtp.extend((0..160).map(|_| mulaw_encode(2_000)));
        let mut callee_rtp = vec![0x80, 0x00, 0x00, 0x02, 0, 0, 0, 160, 0x55, 0x66, 0x77, 0x88];
        callee_rtp.extend((0..160).map(|_| mulaw_encode(1_000)));
        caller
            .send_to(
                &caller_rtp,
                relay.caller_addr(ip).expect("caller relay addr"),
            )
            .await
            .expect("send caller RTP");
        let mut buffer = [0u8; 512];
        timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
            .await
            .expect("forward timeout")
            .expect("forward recv");
        callee
            .send_to(
                &callee_rtp,
                relay.callee_addr(ip).expect("callee relay addr"),
            )
            .await
            .expect("send callee RTP");
        timeout(Duration::from_secs(1), caller.recv_from(&mut buffer))
            .await
            .expect("reverse forward timeout")
            .expect("reverse forward recv");
        capture.close_call("call-relay-capture");

        let bytes = std::fs::read(capture.call_file("call-relay-capture")).expect("pcap");
        assert_eq!(&bytes[..4], &[0xd4, 0xc3, 0xb2, 0xa1]);
        assert!(bytes
            .windows(caller_rtp.len())
            .any(|window| window == caller_rtp.as_slice()));
        assert!(bytes
            .windows(callee_rtp.len())
            .any(|window| window == callee_rtp.as_slice()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn relay_forwards_rtcp_with_protocol_validation() {
        let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay");
        relay.set_peer(true, caller.local_addr().expect("addr"));
        relay.set_peer(false, callee.local_addr().expect("addr"));

        let rr = crate::rtcp::ReceiverReport {
            ssrc: 0x0102_0304,
            reports: vec![crate::rtcp::ReportBlock {
                ssrc: 0x0506_0708,
                fraction_lost: 1,
                cumulative_lost: -2,
                extended_highest_seq: 10,
                jitter: 3,
                last_sr: 4,
                delay_since_last_sr: 5,
            }],
        };
        let packet = crate::rtcp::encode_receiver_report(&rr);
        caller
            .send_to(
                &packet,
                relay
                    .caller_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    .expect("addr"),
            )
            .await
            .expect("send RTCP");
        let mut buffer = [0u8; 128];
        let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
            .await
            .expect("RTCP timeout")
            .expect("RTCP recv");
        assert_eq!(
            crate::rtcp::parse_rtcp(&buffer[..len]).expect("parse RTCP"),
            vec![crate::rtcp::RtcpPacket::ReceiverReport(rr)]
        );
    }

    #[tokio::test]
    async fn relays_packets_in_both_directions() {
        let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay sockets");
        relay.set_peer(true, caller.local_addr().expect("caller address"));
        relay.set_peer(false, callee.local_addr().expect("callee address"));

        let caller_payload = b"caller-rtp";
        let caller_relay_addr = relay
            .caller_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .expect("caller relay address");
        caller
            .send_to(caller_payload, caller_relay_addr)
            .await
            .expect("send caller RTP");
        let mut buffer = [0u8; 64];
        let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut buffer))
            .await
            .expect("callee timeout")
            .expect("callee receive");
        assert_eq!(&buffer[..len], caller_payload);

        let callee_payload = b"callee-rtp";
        callee
            .send_to(
                callee_payload,
                relay
                    .callee_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    .expect("callee relay address"),
            )
            .await
            .expect("send callee RTP");
        let (len, _) = timeout(Duration::from_secs(1), caller.recv_from(&mut buffer))
            .await
            .expect("caller timeout")
            .expect("caller receive");
        assert_eq!(&buffer[..len], callee_payload);
    }

    #[test]
    fn reads_audio_address_from_media_connection_line() {
        let sdp = b"v=0\r\nc=IN IP4 192.0.2.1\r\nm=audio 4000 RTP/AVP 0\r\nc=IN IP4 192.0.2.2\r\nm=video 5000 RTP/AVP 96\r\nc=IN IP4 192.0.2.3\r\n";
        assert_eq!(
            sdp_audio_addr(sdp),
            Some(SocketAddr::from(([192, 0, 2, 2], 4000)))
        );
    }

    #[test]
    fn rejects_sdp_without_audio() {
        let sdp = b"v=0\r\ns=-\r\nt=0 0\r\nm=video 4000 RTP/AVP 96\r\n";
        let relay = SocketAddr::from(([127, 0, 0, 1], 40000));
        assert!(rewrite_sdp(sdp, IpAddr::V4(Ipv4Addr::LOCALHOST), relay).is_none());
    }

    fn rtp_packet(sequence: u16, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0x80, 0x00];
        packet.extend_from_slice(&sequence.to_be_bytes());
        packet.extend_from_slice(&[0, 0, 0, 1, 0x12, 0x34, 0x56, 0x78]);
        packet.extend_from_slice(payload);
        packet
    }

    #[tokio::test]
    async fn pinned_relays_accept_only_the_configured_peer_on_each_leg() {
        let ip = Ipv4Addr::LOCALHOST;
        let caller_a = UdpSocket::bind((ip, 0)).await.unwrap();
        let callee_a = UdpSocket::bind((ip, 0)).await.unwrap();
        let caller_b = UdpSocket::bind((ip, 0)).await.unwrap();
        let callee_b = UdpSocket::bind((ip, 0)).await.unwrap();
        let relay_a = RtpRelay::bind_pinned_streams(ip.into(), 1).await.unwrap();
        let relay_b = RtpRelay::bind_pinned_streams(ip.into(), 1).await.unwrap();
        let to_a = relay_a.caller_addr(ip.into()).unwrap();
        let to_b = relay_b.caller_addr(ip.into()).unwrap();
        let mut buffer = [0; 64];
        let short = Duration::from_millis(50);
        let packet = rtp_packet(1, b"A");

        relay_a.set_peer(false, callee_a.local_addr().unwrap());
        caller_a.send_to(&packet, to_a).await.unwrap();
        assert!(timeout(short, callee_a.recv_from(&mut buffer))
            .await
            .is_err());

        relay_a.set_peer(true, caller_a.local_addr().unwrap());
        relay_b.set_peer(true, caller_b.local_addr().unwrap());
        relay_b.set_peer(false, callee_b.local_addr().unwrap());
        caller_b
            .send_to(&rtp_packet(2, b"B on A"), to_a)
            .await
            .unwrap();
        callee_a
            .send_to(
                &rtp_packet(2, b"A on B"),
                relay_b.callee_addr(ip.into()).unwrap(),
            )
            .await
            .unwrap();
        assert!(timeout(short, callee_a.recv_from(&mut buffer))
            .await
            .is_err());
        assert!(timeout(short, caller_b.recv_from(&mut buffer))
            .await
            .is_err());

        caller_a.send_to(&packet, to_a).await.unwrap();
        let (size, _) = timeout(Duration::from_secs(1), callee_a.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buffer[..size], packet.as_slice());
        let packet_b = rtp_packet(3, b"B");
        caller_b.send_to(&packet_b, to_b).await.unwrap();
        let (size, _) = timeout(Duration::from_secs(1), callee_b.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buffer[..size], packet_b.as_slice());
        let reply = rtp_packet(4, b"B reply");
        callee_b
            .send_to(&reply, relay_b.callee_addr(ip.into()).unwrap())
            .await
            .unwrap();
        let (size, _) = timeout(Duration::from_secs(1), caller_b.recv_from(&mut buffer))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buffer[..size], reply.as_slice());
    }

    #[tokio::test]
    async fn symmetric_rtp_latches_nat_source_and_answers_stun() {
        let caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let caller_addr = caller.local_addr().expect("caller addr");
        let callee_addr = callee.local_addr().expect("callee addr");
        let _stale_caller = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("stale caller socket");
        let _stale_callee = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("stale callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay sockets");
        relay.set_peer(true, _stale_caller.local_addr().expect("stale caller addr"));
        relay.set_peer(
            false,
            _stale_callee.local_addr().expect("stale callee addr"),
        );
        let caller_relay = relay
            .caller_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .expect("caller relay addr");
        let callee_relay = relay
            .callee_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .expect("callee relay addr");

        let stun_request = crate::stun::binding_request([9u8; 12]);
        caller
            .send_to(&stun_request, caller_relay)
            .await
            .expect("send stun");
        let mut buffer = [0u8; 128];
        let (len, from) = timeout(Duration::from_secs(1), caller.recv_from(&mut buffer))
            .await
            .expect("stun response timeout")
            .expect("stun response");
        assert_eq!(from, caller_relay);
        assert_eq!(
            crate::stun::mapped_address(&buffer[..len]),
            Some(caller_addr)
        );

        let callee_rtp = rtp_packet(1, b"callee");
        callee
            .send_to(&callee_rtp, callee_relay)
            .await
            .expect("send callee rtp");
        for _ in 0..100 {
            if relay.peer_addr(false) == Some(callee_addr) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(relay.peer_addr(false), Some(callee_addr));

        let caller_rtp = rtp_packet(2, b"caller");
        caller
            .send_to(&caller_rtp, caller_relay)
            .await
            .expect("send caller rtp");
        let mut callee_buffer = [0u8; 64];
        let (len, _) = timeout(Duration::from_secs(1), callee.recv_from(&mut callee_buffer))
            .await
            .expect("callee relay timeout")
            .expect("callee relay");
        assert_eq!(&callee_buffer[..len], caller_rtp.as_slice());
        assert_eq!(relay.peer_addr(true), Some(caller_addr));

        let callee_reply = rtp_packet(3, b"reply");
        callee
            .send_to(&callee_reply, callee_relay)
            .await
            .expect("send callee reply");
        let mut caller_buffer = [0u8; 64];
        let (len, _) = timeout(Duration::from_secs(1), caller.recv_from(&mut caller_buffer))
            .await
            .expect("caller relay timeout")
            .expect("caller relay");
        assert_eq!(&caller_buffer[..len], callee_reply.as_slice());
    }

    #[tokio::test]
    async fn relays_srtp_packets_with_distinct_leg_keys() {
        let caller_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("caller socket");
        let callee_socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("callee socket");
        let relay = RtpRelay::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("relay sockets");
        relay.set_peer(true, caller_socket.local_addr().expect("caller addr"));
        relay.set_peer(false, callee_socket.local_addr().expect("callee addr"));

        let caller_attr = CryptoAttribute {
            tag: 1,
            suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
            key: (1..=30u8).collect(),
        };
        let callee_attr = CryptoAttribute {
            tag: 1,
            suite: SrtpCryptoSuite::AesCm128HmacSha1_80,
            key: (101..=130u8).collect(),
        };
        relay
            .set_srtp(Some(&caller_attr), Some(&callee_attr))
            .expect("configure SRTP");
        let mut caller_ctx = SrtpContext::from_sdes(&caller_attr).expect("caller ctx");
        let mut callee_ctx = SrtpContext::from_sdes(&callee_attr).expect("callee ctx");

        let plain = rtp_packet(10, b"secure-media");
        let caller_protected = caller_ctx.protect_rtp(&plain).expect("protect caller");
        assert_ne!(caller_protected, plain);
        caller_socket
            .send_to(
                &caller_protected,
                relay
                    .caller_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    .expect("caller relay addr"),
            )
            .await
            .expect("send caller SRTP");
        let mut buffer = [0u8; 128];
        let (len, _) = timeout(Duration::from_secs(1), callee_socket.recv_from(&mut buffer))
            .await
            .expect("callee SRTP timeout")
            .expect("callee SRTP");
        assert_ne!(&buffer[..len], plain.as_slice());
        let callee_plain = callee_ctx
            .unprotect_rtp(&buffer[..len])
            .expect("callee decrypt");
        assert_eq!(callee_plain, plain);

        let reverse = rtp_packet(20, b"secure-reverse");
        let callee_protected = callee_ctx.protect_rtp(&reverse).expect("protect callee");
        callee_socket
            .send_to(
                &callee_protected,
                relay
                    .callee_addr(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    .expect("callee relay addr"),
            )
            .await
            .expect("send callee SRTP");
        let (len, _) = timeout(Duration::from_secs(1), caller_socket.recv_from(&mut buffer))
            .await
            .expect("caller SRTP timeout")
            .expect("caller SRTP");
        let caller_plain = caller_ctx
            .unprotect_rtp(&buffer[..len])
            .expect("caller decrypt");
        assert_eq!(caller_plain, reverse);
    }
}
