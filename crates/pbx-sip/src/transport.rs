use std::net::SocketAddr;

use futures_util::{SinkExt, StreamExt};
use tokio::net::UdpSocket;
use tokio_tungstenite::{
    accept_async, connect_async, tungstenite::protocol::Message, MaybeTlsStream, WebSocketStream,
};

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

/// WebSocket transport for SIP over WebSocket (RFC 7118).
/// Each WebSocket frame = one SIP message.
pub enum WsTransport {
    /// Plain TCP WebSocket (from accept_async)
    Plain(WebSocketStream<tokio::net::TcpStream>),
    /// TLS-capable WebSocket (from connect_async)
    Tls(WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>),
}

impl WsTransport {
    /// Accept an incoming WebSocket connection on a TCP listener
    pub async fn accept(
        stream: tokio::net::TcpStream,
        _local_addr: SocketAddr,
        _peer_addr: SocketAddr,
    ) -> Result<Self, SipError> {
        let ws = accept_async(stream)
            .await
            .map_err(|e| SipError::Transport(e.to_string()))?;
        Ok(WsTransport::Plain(ws))
    }

    /// Connect to a WebSocket server (ws:// only for now)
    pub async fn connect(url: &str) -> Result<Self, SipError> {
        let (ws, _resp) = connect_async(url)
            .await
            .map_err(|e| SipError::Transport(e.to_string()))?;
        let _local_addr = extract_addr_tls(&ws, true)?;
        let _peer_addr = extract_addr_tls(&ws, false)?;
        Ok(WsTransport::Tls(ws))
    }

    pub fn local_addr(&self) -> Result<SocketAddr, SipError> {
        match self {
            WsTransport::Plain(ws) => ws
                .get_ref()
                .local_addr()
                .map_err(|e| SipError::Transport(e.to_string())),
            WsTransport::Tls(ws) => extract_addr_tls(ws, true),
        }
    }

    pub fn peer_addr(&self) -> SocketAddr {
        match self {
            WsTransport::Plain(ws) => ws
                .get_ref()
                .peer_addr()
                .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap()),
            WsTransport::Tls(ws) => {
                extract_addr_tls(ws, false).unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap())
            }
        }
    }

    /// Receive one WebSocket message as SIP message
    pub async fn recv(&mut self) -> Result<(Vec<u8>, SocketAddr), SipError> {
        let peer = self.peer_addr();
        loop {
            let msg = match self {
                WsTransport::Plain(ws) => ws.next().await,
                WsTransport::Tls(ws) => ws.next().await,
            };
            match msg {
                Some(Ok(Message::Binary(data))) => return Ok((data, peer)),
                Some(Ok(Message::Text(text))) => return Ok((text.into_bytes(), peer)),
                Some(Ok(Message::Close(_))) => {
                    return Err(SipError::Transport("WebSocket closed".to_string()))
                }
                Some(Ok(_)) => continue,
                Some(Err(e)) => return Err(SipError::Transport(e.to_string())),
                None => return Err(SipError::Transport("WebSocket stream ended".to_string())),
            }
        }
    }

    /// Send a SIP message over WebSocket
    pub async fn send(&mut self, buf: &[u8], _target: SocketAddr) -> Result<(), SipError> {
        let msg = Message::Binary(buf.to_vec());
        match self {
            WsTransport::Plain(ws) => ws
                .send(msg)
                .await
                .map_err(|e| SipError::Transport(e.to_string()))?,
            WsTransport::Tls(ws) => ws
                .send(msg)
                .await
                .map_err(|e| SipError::Transport(e.to_string()))?,
        }
        Ok(())
    }

    /// Close the WebSocket connection
    pub async fn close(&mut self) -> Result<(), SipError> {
        match self {
            WsTransport::Plain(ws) => ws
                .close(None)
                .await
                .map_err(|e| SipError::Transport(e.to_string()))?,
            WsTransport::Tls(ws) => ws
                .close(None)
                .await
                .map_err(|e| SipError::Transport(e.to_string()))?,
        }
        Ok(())
    }
}

/// Extract local or peer address from a WebSocketStream<MaybeTlsStream<TcpStream>>
fn extract_addr_tls(
    ws: &WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    is_local: bool,
) -> Result<SocketAddr, SipError> {
    let stream = ws.get_ref();
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            if is_local {
                tcp.local_addr()
                    .map_err(|e| SipError::Transport(e.to_string()))
            } else {
                tcp.peer_addr()
                    .map_err(|e| SipError::Transport(e.to_string()))
            }
        }
        MaybeTlsStream::NativeTls(tls) => {
            let tcp = tls.get_ref().get_ref().get_ref();
            if is_local {
                tcp.local_addr()
                    .map_err(|e| SipError::Transport(e.to_string()))
            } else {
                tcp.peer_addr()
                    .map_err(|e| SipError::Transport(e.to_string()))
            }
        }
        _ => Err(SipError::Transport(
            "Unknown MaybeTlsStream variant".to_string(),
        )),
    }
}
