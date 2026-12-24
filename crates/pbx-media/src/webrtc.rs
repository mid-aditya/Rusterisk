//! WebRTC SFU (Selective Forwarding Unit) using str0m for ICE/DTLS/SRTP handling.
//!
//! This module provides a WebRTC media server that can accept browser WebRTC
//! connections and forward RTP packets between participants in a conference.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fastrand;
use str0m::change::{SdpAnswer, SdpApi, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

/// WebRTC peer connection state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerState {
    /// ICE gathering and DTLS handshake in progress
    Connecting,
    /// ICE connected, DTLS established, SRTP ready
    Connected,
    /// Connection failed or closed
    Failed,
    /// Connection closed gracefully
    Closed,
}

/// A WebRTC peer in the SFU
pub struct WebRtcPeer {
    pub peer_id: String,
    pub rtc: Rtc,
    pub media_mid: Option<Mid>,
    pub state: PeerState,
    pub media_kind: MediaKind,
    pub ssrc: u32,
    /// Pending offer for remote answer handling
    pub pending_offer: Option<SdpPendingOffer>,
}

/// Events from the WebRTC SFU
#[derive(Debug)]
pub enum SfuEvent {
    /// A new peer joined the conference
    PeerJoined {
        peer_id: String,
        media_kind: MediaKind,
    },
    /// A peer left the conference
    PeerLeft { peer_id: String },
    /// ICE state changed for a peer
    IceStateChanged { peer_id: String, connected: bool },
    /// DTLS state changed for a peer
    DtlsStateChanged { peer_id: String, connected: bool },
    /// Media received from a peer (for forwarding to others) - simplified version
    MediaReceived {
        peer_id: String,
        media_kind: MediaKind,
        packet: Bytes,
    },
    /// Full MediaData received from a peer - for actual SFU forwarding
    /// Using a reference-counted wrapper since MediaData doesn't implement Clone
    MediaDataReceived {
        from_peer_id: String,
        media_data: Arc<str0m::media::MediaData>,
    },
    /// Error occurred
    Error { peer_id: String, error: String },
    /// Local SDP offer generated for a peer
    LocalOffer { peer_id: String, sdp: String },
    /// Local ICE candidate generated for a peer
    LocalCandidate { peer_id: String, candidate: String },
}

/// WebRTC SFU for multi-party conferences
pub struct WebRtcSfu {
    /// The UDP socket for receiving ICE/DTLS/SRTP packets
    socket: Arc<UdpSocket>,
    /// Active peers in the conference (shared with the event loop)
    peers: Arc<Mutex<HashMap<String, WebRtcPeer>>>,
    /// Event sender for SFU events
    event_tx: mpsc::UnboundedSender<SfuEvent>,
    /// Task handle for the main event loop
    task_handle: Option<JoinHandle<()>>,
}

fn lock_peers(
    peers: &Mutex<HashMap<String, WebRtcPeer>>,
) -> std::sync::MutexGuard<'_, HashMap<String, WebRtcPeer>> {
    peers
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl WebRtcSfu {
    /// Create a new WebRTC SFU bound to the given IP address
    pub async fn bind(
        bind_ip: std::net::IpAddr,
    ) -> std::io::Result<(Self, mpsc::UnboundedReceiver<SfuEvent>)> {
        let socket = Arc::new(UdpSocket::bind(SocketAddr::new(bind_ip, 0)).await?);
        let (event_tx, event_rx) = mpsc::unbounded_channel();

        Ok((
            Self {
                socket,
                peers: Arc::new(Mutex::new(HashMap::new())),
                event_tx,
                task_handle: None,
            },
            event_rx,
        ))
    }

    /// Get the local socket address
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Add a new WebRTC peer to the conference
    /// Returns the local SDP offer that should be sent to the remote peer
    pub async fn add_peer(&self, peer_id: String, media_kind: MediaKind) -> Result<String, String> {
        let exists = lock_peers(&self.peers).contains_key(&peer_id);
        if exists {
            return Err(format!("Peer {} already exists", peer_id));
        }

        // Generate SSRC for this peer
        let ssrc = fastrand::u32(1..=0xFFFF_FFFE);

        // Build Rtc instance with ice-lite for server mode
        let mut rtc = RtcConfig::new().set_ice_lite(true).build(Instant::now());

        // Add local ICE candidate (our server address)
        let local_addr = self.socket.local_addr().map_err(|e| e.to_string())?;
        let candidate = Candidate::host(local_addr, "udp")
            .map_err(|e| format!("Failed to create candidate: {}", e))?;
        rtc.add_local_candidate(candidate);

        // Create media section
        let mut sdp_api: SdpApi<'_> = rtc.sdp_api();
        let mid = sdp_api.add_media(
            media_kind,
            Direction::SendRecv,
            None, // stream_id
            None, // track_id
            None, // simulcast
        );

        // Generate local offer
        let Some((offer, pending)) = sdp_api.apply() else {
            return Err("Failed to create offer".to_string());
        };
        let sdp = offer.to_string();

        let peer = WebRtcPeer {
            peer_id: peer_id.clone(),
            rtc,
            media_mid: Some(mid),
            state: PeerState::Connecting,
            media_kind,
            ssrc,
            pending_offer: Some(pending),
        };

        lock_peers(&self.peers).insert(peer_id.clone(), peer);

        // Emit event
        let _ = self.event_tx.send(SfuEvent::PeerJoined {
            peer_id: peer_id.clone(),
            media_kind,
        });
        let _ = self.event_tx.send(SfuEvent::LocalOffer {
            peer_id: peer_id.clone(),
            sdp: sdp.clone(),
        });

        Ok(sdp)
    }

    /// Accept a remote SDP offer for a new peer and return the local SDP answer.
    pub fn accept_offer(
        &self,
        peer_id: &str,
        media_kind: MediaKind,
        offer_sdp: &str,
    ) -> Result<String, String> {
        let exists = lock_peers(&self.peers).contains_key(peer_id);
        if exists {
            return Err(format!("Peer {peer_id} already exists"));
        }
        let offer =
            SdpOffer::from_sdp_string(offer_sdp).map_err(|e| format!("Invalid SDP offer: {e}"))?;
        let ssrc = fastrand::u32(1..=0xFFFF_FFFE);
        let mut rtc = RtcConfig::new().set_ice_lite(true).build(Instant::now());
        let local_addr = self.socket.local_addr().map_err(|e| e.to_string())?;
        let candidate = Candidate::host(local_addr, "udp")
            .map_err(|e| format!("Failed to create candidate: {e}"))?;
        rtc.add_local_candidate(candidate);
        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| format!("Failed to accept offer: {e}"))?;
        let sdp = answer.to_sdp_string();
        lock_peers(&self.peers).insert(
            peer_id.to_string(),
            WebRtcPeer {
                peer_id: peer_id.to_string(),
                rtc,
                media_mid: None,
                state: PeerState::Connecting,
                media_kind,
                ssrc,
                pending_offer: None,
            },
        );
        let _ = self.event_tx.send(SfuEvent::PeerJoined {
            peer_id: peer_id.to_string(),
            media_kind,
        });
        Ok(sdp)
    }

    /// Accept a remote audio SDP offer and return the local SDP answer.
    pub fn accept_audio_offer(&self, peer_id: &str, offer_sdp: &str) -> Result<String, String> {
        self.accept_offer(peer_id, MediaKind::Audio, offer_sdp)
    }

    /// Set the remote SDP answer for a peer
    pub fn set_remote_answer(&self, peer_id: &str, answer: SdpAnswer) -> Result<(), String> {
        let mut peers = lock_peers(&self.peers);
        if let Some(peer) = peers.get_mut(peer_id) {
            let pending = peer
                .pending_offer
                .take()
                .ok_or_else(|| "No pending offer for this peer".to_string())?;

            let sdp_api = peer.rtc.sdp_api();
            sdp_api
                .accept_answer(pending, answer)
                .map_err(|e| format!("Failed to accept answer: {}", e))?;

            peer.state = PeerState::Connecting;
            Ok(())
        } else {
            Err(format!("Peer {} not found", peer_id))
        }
    }

    /// Add a remote ICE candidate for a peer
    pub fn add_ice_candidate(&self, peer_id: &str, candidate: Candidate) -> Result<(), String> {
        let mut peers = lock_peers(&self.peers);
        if let Some(peer) = peers.get_mut(peer_id) {
            peer.rtc.add_remote_candidate(candidate);
            Ok(())
        } else {
            Err(format!("Peer {} not found", peer_id))
        }
    }

    /// Remove a peer from the conference
    pub fn remove_peer(&self, peer_id: &str) {
        if lock_peers(&self.peers).remove(peer_id).is_some() {
            let _ = self.event_tx.send(SfuEvent::PeerLeft {
                peer_id: peer_id.to_string(),
            });
        }
    }

    /// Check if a peer is connected (ICE + DTLS + SRTP established)
    pub fn is_peer_connected(&self, peer_id: &str) -> bool {
        lock_peers(&self.peers)
            .get(peer_id)
            .map(|p| p.rtc.is_connected())
            .unwrap_or(false)
    }

    /// Get the peer's SSRC
    pub fn get_ssrc(&self, peer_id: &str) -> Option<u32> {
        lock_peers(&self.peers).get(peer_id).map(|p| p.ssrc)
    }

    /// Forward media data to all other connected peers using the Writer API
    pub fn forward_media_data(
        &self,
        from_peer_id: &str,
        media_data: &Arc<str0m::media::MediaData>,
    ) {
        let now = Instant::now();

        // Get the payload type and media time from incoming media
        let _pt = media_data.pt;
        let rtp_time = media_data.time;
        let data = media_data.data.clone();
        let rid = media_data.rid.clone();
        let params = media_data.params.clone();

        let mut peers = lock_peers(&self.peers);
        for (peer_id, peer) in peers.iter_mut() {
            if peer_id != from_peer_id && peer.rtc.is_connected() {
                if let Some(mid) = peer.media_mid {
                    if let Some(writer) = peer.rtc.writer(mid) {
                        // Try to match the incoming PT to the peer's local PT
                        let local_pt = writer.match_params(params.clone());

                        if let Some(local_pt) = local_pt {
                            // Write the media frame using the builder pattern
                            let writer_with_rid = if let Some(rid) = rid.clone() {
                                writer.rid(rid)
                            } else {
                                writer
                            };

                            let result = writer_with_rid.write(local_pt, now, rtp_time, &*data);
                            if let Err(e) = result {
                                warn!(peer_id = %peer_id, error = %e, "Failed to write media frame");
                            }
                        } else {
                            debug!(peer_id = %peer_id, "Could not match payload parameters for forwarding");
                        }
                    }
                }
            }
        }
    }

    /// Start the SFU event loop
    pub fn start(&mut self) {
        let socket = self.socket.clone();
        let peers = self.peers.clone();
        let event_tx = self.event_tx.clone();

        let handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];

            loop {
                let mut transmits = Vec::new();
                let mut next_timeout = Instant::now() + Duration::from_millis(50);
                {
                    let mut guard = lock_peers(&peers);
                    for (peer_id, peer) in guard.iter_mut() {
                        loop {
                            match peer.rtc.poll_output() {
                                Ok(Output::Transmit(transmit)) => transmits.push(transmit),
                                Ok(Output::Event(event)) => {
                                    Self::handle_event(&event_tx, peer_id, event);
                                }
                                Ok(Output::Timeout(timeout)) => {
                                    next_timeout = next_timeout.min(timeout);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                    }
                }
                for transmit in transmits {
                    if let Err(e) = socket
                        .send_to(&transmit.contents, transmit.destination)
                        .await
                    {
                        warn!(error = %e, "Failed to send datagram");
                    }
                }

                // Wait for incoming packets or timeout
                let wait_duration = next_timeout
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(1));

                // Use select to wait for either socket data or timeout
                tokio::select! {
                    biased;
                    res = socket.recv_from(&mut buf) => {
                        match res {
                            Ok((len, src)) => {
                                let data = Bytes::copy_from_slice(&buf[..len]);
                                let local_addr = socket.local_addr().unwrap_or(src);
                                let mut guard = lock_peers(&peers);
                                for (peer_id, peer) in guard.iter_mut() {
                                    let receive = Receive::new(
                                        Protocol::Udp,
                                        src,
                                        local_addr,
                                        &data,
                                    );

                                    if let Ok(receive) = receive {
                                        let input = Input::Receive(Instant::now(), receive);
                                        if let Err(e) = peer.rtc.handle_input(input) {
                                            debug!(peer_id = %peer_id, error = %e, "Failed to handle input");
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                warn!(error = %e, "SFU socket receive error");
                                break;
                            }
                        }
                    }
                    _ = tokio::time::sleep(wait_duration) => {
                        // Timeout - loop will poll outputs
                    }
                }
            }
        });

        self.task_handle = Some(handle);
    }

    /// Handle RTC events
    fn handle_event(event_tx: &mpsc::UnboundedSender<SfuEvent>, peer_id: &str, event: Event) {
        match event {
            Event::IceConnectionStateChange(state) => {
                let connected = state.is_connected();
                let _ = event_tx.send(SfuEvent::IceStateChanged {
                    peer_id: peer_id.to_string(),
                    connected,
                });
                if connected {
                    // When ICE connected, might also be fully connected
                    let _ = event_tx.send(SfuEvent::DtlsStateChanged {
                        peer_id: peer_id.to_string(),
                        connected: true,
                    });
                }
            }
            Event::Connected => {
                let _ = event_tx.send(SfuEvent::DtlsStateChanged {
                    peer_id: peer_id.to_string(),
                    connected: true,
                });
            }
            Event::Closed => {
                let _ = event_tx.send(SfuEvent::PeerLeft {
                    peer_id: peer_id.to_string(),
                });
            }
            Event::MediaData(media_data) => {
                // Forward media to all other peers
                // Get media kind from codec
                let media_kind = media_data.params.spec().codec.kind();

                // Emit simplified event
                let _ = event_tx.send(SfuEvent::MediaReceived {
                    peer_id: peer_id.to_string(),
                    media_kind,
                    packet: Bytes::from(media_data.data.as_ref().to_vec()),
                });

                // Also emit full MediaData for actual forwarding (using Arc since MediaData doesn't implement Clone)
                let _ = event_tx.send(SfuEvent::MediaDataReceived {
                    from_peer_id: peer_id.to_string(),
                    media_data: Arc::new(media_data),
                });
            }
            _ => {
                debug!(peer_id = %peer_id, event = ?event, "Unhandled event");
            }
        }
    }

    /// Stop the SFU
    pub fn stop(&mut self) {
        if let Some(handle) = self.task_handle.take() {
            handle.abort();
        }
    }
}

impl Drop for WebRtcSfu {
    fn drop(&mut self) {
        self.stop();
    }
}

/// WebRTC SDP helpers for generating and parsing WebRTC SDP
pub mod sdp {
    use std::net::{IpAddr, SocketAddr};

    use crate::{rewrite_sdp, sdp_audio_addr};

    /// Parse SDP answer and extract connection info
    pub fn parse_answer(sdp: &str) -> Option<SocketAddr> {
        sdp_audio_addr(sdp.as_bytes())
    }

    /// Rewrite SDP for the SFU's advertised IP and relay port
    pub fn rewrite_for_sfu(sdp: &[u8], advertise_ip: IpAddr, relay_port: u16) -> Option<Vec<u8>> {
        let relay_addr = SocketAddr::new(advertise_ip, relay_port);
        rewrite_sdp(sdp, advertise_ip, relay_addr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    #[tokio::test]
    async fn test_sfu_bind() {
        let (sfu, _rx) = WebRtcSfu::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("Failed to bind SFU");
        let addr = sfu.local_addr().expect("Get local addr");
        assert_eq!(addr.ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
    }

    #[tokio::test]
    async fn test_add_peer_generates_offer() {
        let (sfu, _rx) = WebRtcSfu::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("Failed to bind SFU");

        let offer = sfu
            .add_peer("peer1".to_string(), MediaKind::Audio)
            .await
            .expect("Failed to add peer");

        assert!(offer.contains("v=0"));
        assert!(offer.contains("m=audio"));
    }

    #[tokio::test]
    async fn accept_offer_returns_answer_accepted_by_offerer() {
        let (sfu, _rx) = WebRtcSfu::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("Failed to bind SFU");

        let mut offerer = RtcConfig::new().build(Instant::now());
        let mut sdp_api = offerer.sdp_api();
        sdp_api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let Some((offer, pending)) = sdp_api.apply() else {
            panic!("offer should be generated");
        };
        let offer_sdp = offer.to_sdp_string();
        let answer_sdp = sfu
            .accept_offer("peer-in", MediaKind::Audio, &offer_sdp)
            .expect("accept offer");
        assert!(answer_sdp.contains("v=0"));
        assert!(answer_sdp.contains("m=audio"));
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer");
        offerer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("offerer accepts answer");
    }

    #[tokio::test]
    async fn accepts_audio_offer_while_event_loop_runs() {
        let (mut sfu, _rx) = WebRtcSfu::bind(IpAddr::V4(Ipv4Addr::LOCALHOST))
            .await
            .expect("Failed to bind SFU");
        sfu.start();
        let sfu = Arc::new(sfu);

        let mut offerer = RtcConfig::new().build(Instant::now());
        let mut sdp_api = offerer.sdp_api();
        sdp_api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
        let Some((offer, pending)) = sdp_api.apply() else {
            panic!("offer should be generated");
        };
        let offer_sdp = offer.to_sdp_string();
        let answer_sdp = sfu
            .accept_audio_offer("peer-live", &offer_sdp)
            .expect("accept offer while running");
        let answer = SdpAnswer::from_sdp_string(&answer_sdp).expect("parse answer");
        offerer
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("offerer accepts answer");
        assert!(sfu.get_ssrc("peer-live").is_some());
        sfu.remove_peer("peer-live");
        assert!(sfu.get_ssrc("peer-live").is_none());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
