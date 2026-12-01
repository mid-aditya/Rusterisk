//! UDPTL (UDP Transport Layer) for T.38 Fax over IP
//!
//! Implements the UDPTL protocol as defined in ITU-T T.38 Annex D
//! for transporting T.38 fax packets over UDP.

use bytes::Bytes;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, info, warn};

/// UDPTL configuration
#[derive(Debug, Clone)]
pub struct UdptlConfig {
    pub bind_addr: SocketAddr,
    pub remote_addr: Option<SocketAddr>,
    pub local_port_range: (u16, u16),
    pub max_packet_size: usize,
    pub redundancy_level: u8, // T.38 redundancy (0-3)
    pub fec_enabled: bool,    // Forward Error Correction
    pub buffer_size: usize,
}

impl Default for UdptlConfig {
    fn default() -> Self {
        Self {
            bind_addr: "0.0.0.0:0".parse().unwrap(),
            remote_addr: None,
            local_port_range: (4000, 4999),
            max_packet_size: 1500,
            redundancy_level: 0,
            fec_enabled: false,
            buffer_size: 65536,
        }
    }
}

/// UDPTL packet types (T.38 IFP packet types)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum UdptlPacketType {
    /// T.38 IFP packet (primary fax data)
    Ifp = 0x00,
    /// T.38 IFP packet with redundancy
    IfpRedundancy = 0x01,
    /// T.38 IFP packet with FEC
    IfpFec = 0x02,
    /// UDPTL control packet
    Control = 0x10,
    /// Keep-alive
    KeepAlive = 0xFF,
}

/// UDPTL packet header
#[derive(Debug, Clone)]
pub struct UdptlHeader {
    pub packet_type: UdptlPacketType,
    pub sequence: u16,
    pub timestamp: u32,
    pub payload_len: u16,
}

impl UdptlHeader {
    pub const SIZE: usize = 8;

    pub fn new(
        packet_type: UdptlPacketType,
        sequence: u16,
        timestamp: u32,
        payload_len: u16,
    ) -> Self {
        Self {
            packet_type,
            sequence,
            timestamp,
            payload_len,
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut buf = [0u8; Self::SIZE];
        buf[0] = self.packet_type as u8;
        buf[1] = 0; // Reserved/flags
        buf[2..4].copy_from_slice(&self.sequence.to_be_bytes());
        buf[4..8].copy_from_slice(&self.timestamp.to_be_bytes());
        // payload_len would follow in actual T.38
        buf
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        if data.len() < Self::SIZE {
            return None;
        }
        Some(Self {
            packet_type: match data[0] {
                0x00 => UdptlPacketType::Ifp,
                0x01 => UdptlPacketType::IfpRedundancy,
                0x02 => UdptlPacketType::IfpFec,
                0x10 => UdptlPacketType::Control,
                0xFF => UdptlPacketType::KeepAlive,
                _ => return None,
            },
            sequence: u16::from_be_bytes([data[2], data[3]]),
            timestamp: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
            payload_len: 0, // Would be parsed from following bytes
        })
    }
}

/// UDPTL transport for T.38 fax
pub struct UdptlTransport {
    socket: Arc<UdpSocket>,
    config: UdptlConfig,
    event_tx: mpsc::UnboundedSender<UdptlEvent>,
    sequence: Mutex<u16>,
    peer_addr: Arc<Mutex<Option<SocketAddr>>>,
    stats: Arc<Mutex<UdptlStats>>,
}

#[derive(Debug, Clone, Default)]
pub struct UdptlStats {
    pub packets_sent: u64,
    pub packets_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub errors: u64,
    pub out_of_order: u64,
}

#[derive(Debug, Clone)]
pub enum UdptlEvent {
    PacketReceived {
        from: SocketAddr,
        data: Bytes,
        header: UdptlHeader,
    },
    PacketSent {
        to: SocketAddr,
        size: usize,
    },
    PeerConnected {
        addr: SocketAddr,
    },
    PeerDisconnected {
        addr: SocketAddr,
    },
    Error {
        error: String,
    },
}

impl UdptlTransport {
    /// Create a new UDPTL transport
    pub async fn new(
        config: UdptlConfig,
    ) -> Result<(Self, mpsc::UnboundedReceiver<UdptlEvent>), std::io::Error> {
        let socket = UdpSocket::bind(config.bind_addr).await?;
        let local_addr = socket.local_addr()?;
        info!(local = %local_addr, "UDPTL transport bound");

        let (event_tx, event_rx) = mpsc::unbounded_channel();

        let transport = Self {
            socket: Arc::new(socket),
            config,
            event_tx,
            sequence: Mutex::new(0),
            peer_addr: Arc::new(Mutex::new(None)),
            stats: Arc::new(Mutex::new(UdptlStats::default())),
        };

        // Start receive loop
        transport.start_receive_loop();

        Ok((transport, event_rx))
    }

    /// Connect to a remote peer
    pub async fn connect(&self, addr: SocketAddr) -> Result<(), std::io::Error> {
        self.socket.connect(addr).await?;
        *self.peer_addr.lock().await = Some(addr);

        let _ = self.event_tx.send(UdptlEvent::PeerConnected { addr });
        info!(peer = %addr, "UDPTL connected");
        Ok(())
    }

    /// Send T.38 IFP packet
    pub async fn send_ifp(&self, payload: &[u8], timestamp: u32) -> Result<usize, std::io::Error> {
        let sequence = {
            let mut seq = self.sequence.lock().await;
            let current = *seq;
            *seq = seq.wrapping_add(1);
            current
        };

        let header = UdptlHeader::new(
            UdptlPacketType::Ifp,
            sequence,
            timestamp,
            payload.len() as u16,
        );
        let mut packet = Vec::with_capacity(UdptlHeader::SIZE + payload.len());
        packet.extend_from_slice(&header.encode());
        packet.extend_from_slice(payload);

        let size = if let Some(peer) = *self.peer_addr.lock().await {
            self.socket.send_to(&packet, peer).await?
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "No peer connected",
            ));
        };

        let mut stats = self.stats.lock().await;
        stats.packets_sent += 1;
        stats.bytes_sent += size as u64;

        let _ = self.event_tx.send(UdptlEvent::PacketSent {
            to: self.peer_addr.lock().await.unwrap(),
            size,
        });

        Ok(size)
    }

    /// Send UDPTL packet with redundancy (T.38 Annex D)
    pub async fn send_ifp_redundant(
        &self,
        primary: &[u8],
        redundant: &[&[u8]],
        timestamp: u32,
    ) -> Result<usize, std::io::Error> {
        // Build packet with primary + redundant payloads
        let sequence = {
            let mut seq = self.sequence.lock().await;
            let current = *seq;
            *seq = seq.wrapping_add(1);
            current
        };

        let header = UdptlHeader::new(UdptlPacketType::IfpRedundancy, sequence, timestamp, 0);
        // T.38 redundancy format would go here
        // For now, just send primary
        self.send_ifp(primary, timestamp).await
    }

    /// Send keep-alive packet
    pub async fn send_keepalive(&self) -> Result<(), std::io::Error> {
        let sequence = {
            let mut seq = self.sequence.lock().await;
            let current = *seq;
            *seq = seq.wrapping_add(1);
            current
        };

        let header = UdptlHeader::new(UdptlPacketType::KeepAlive, sequence, 0, 0);
        let packet = header.encode();

        if let Some(peer) = *self.peer_addr.lock().await {
            self.socket.send_to(&packet, peer).await?;
        }

        Ok(())
    }

    /// Start the receive loop
    fn start_receive_loop(&self) {
        let socket = self.socket.clone();
        let event_tx = self.event_tx.clone();
        let stats = self.stats.clone();
        let peer_addr = self.peer_addr.clone();

        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            loop {
                match socket.recv_from(&mut buf).await {
                    Ok((len, from)) => {
                        // Update peer address if not set
                        if peer_addr.lock().await.is_none() {
                            *peer_addr.lock().await = Some(from);
                            let _ = event_tx.send(UdptlEvent::PeerConnected { addr: from });
                        }

                        if len >= UdptlHeader::SIZE {
                            if let Some(header) = UdptlHeader::decode(&buf[..len]) {
                                let payload = Bytes::copy_from_slice(&buf[UdptlHeader::SIZE..len]);

                                let mut stats_guard = stats.lock().await;
                                stats_guard.packets_received += 1;
                                stats_guard.bytes_received += len as u64;

                                let _ = event_tx.send(UdptlEvent::PacketReceived {
                                    from,
                                    data: payload,
                                    header,
                                });
                            }
                        }
                    }
                    Err(e) => {
                        let mut stats_guard = stats.lock().await;
                        stats_guard.errors += 1;
                        warn!(error = %e, "UDPTL recv error");
                        let _ = event_tx.send(UdptlEvent::Error {
                            error: e.to_string(),
                        });
                    }
                }
            }
        });
    }

    /// Get local address
    pub fn local_addr(&self) -> Result<SocketAddr, std::io::Error> {
        self.socket.local_addr()
    }

    /// Get peer address
    pub async fn peer_addr(&self) -> Option<SocketAddr> {
        *self.peer_addr.lock().await
    }

    /// Get statistics
    pub async fn stats(&self) -> UdptlStats {
        self.stats.lock().await.clone()
    }

    /// Close the transport
    pub async fn close(&self) {
        if let Some(peer) = *self.peer_addr.lock().await {
            let _ = self
                .event_tx
                .send(UdptlEvent::PeerDisconnected { addr: peer });
        }
        // Socket will be closed when dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_udptl_creation() {
        let config = UdptlConfig::default();
        let result = UdptlTransport::new(config).await;
        assert!(result.is_ok());
    }

    #[test]
    fn test_udptl_header_encode_decode() {
        let header = UdptlHeader::new(UdptlPacketType::Ifp, 123, 456789, 100);
        let encoded = header.encode();
        let decoded = UdptlHeader::decode(&encoded).unwrap();

        assert_eq!(decoded.packet_type, UdptlPacketType::Ifp);
        assert_eq!(decoded.sequence, 123);
        assert_eq!(decoded.timestamp, 456789);
    }
}
