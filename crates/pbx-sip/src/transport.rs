use std::net::SocketAddr;

use tokio::net::UdpSocket;

use crate::error::SipError;

/// Minimal UDP SIP transport. One datagram = one SIP message (correct for UDP
/// SIP; TCP/TLS/WS transports arrive in later phases).
pub struct UdpTransport {
    socket: UdpSocket,
}

impl UdpTransport {
    pub async fn bind(addr: SocketAddr) -> Result<Self, SipError> {
        let socket = UdpSocket::bind(addr).await?;
        Ok(Self { socket })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, SipError> {
        Ok(self.socket.local_addr()?)
    }

    /// Receive one datagram as owned bytes.
    ///
    /// Returns owned data (rather than borrowing a caller buffer) so the recv
    /// future can live inside a `tokio::select!` without holding a `&mut`
    /// borrow across another await.
    ///
    /// ponytail: one 64 KiB allocation per datagram. Upgrade path: pooled
    /// receive buffers once the high-PPS/media path is tuned.
    pub async fn recv(&self) -> Result<(Vec<u8>, SocketAddr), SipError> {
        let mut buf = vec![0u8; 65_535];
        let (n, peer) = self.socket.recv_from(&mut buf).await?;
        buf.truncate(n);
        Ok((buf, peer))
    }

    pub async fn send(&self, buf: &[u8], target: SocketAddr) -> Result<(), SipError> {
        self.socket.send_to(buf, target).await?;
        Ok(())
    }
}
