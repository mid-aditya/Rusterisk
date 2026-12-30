use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use futures_util::{SinkExt, StreamExt};
use pbx_core::Transport;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio_tungstenite::{
    accept_async, connect_async, tungstenite::protocol::Message, MaybeTlsStream, WebSocketStream,
};

use crate::error::SipError;
use crate::tls::ReloadableTlsAcceptor;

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

fn find_stream_header_end(buffer: &[u8]) -> Option<usize> {
    if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some(position + 4);
    }
    buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|position| position + 2)
}

pub fn split_sip_messages(buffer: &mut Vec<u8>) -> Result<Vec<Vec<u8>>, SipError> {
    split_sip_messages_limited(buffer, usize::MAX)
}

fn split_sip_messages_limited(
    buffer: &mut Vec<u8>,
    frame_limit: usize,
) -> Result<Vec<Vec<u8>>, SipError> {
    let mut messages = Vec::new();
    while let Some(header_end) = find_stream_header_end(buffer) {
        let content_length = {
            let head = std::str::from_utf8(&buffer[..header_end])
                .map_err(|_| SipError::Malformed("stream header is not valid UTF-8".into()))?;
            let mut length = 0usize;
            for line in head.lines().skip(1) {
                if line.is_empty() {
                    break;
                }
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                let name = name.trim();
                if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("l") {
                    length = value.trim().parse::<usize>().map_err(|_| {
                        SipError::Malformed("invalid Content-Length in stream message".into())
                    })?;
                    break;
                }
            }
            length
        };
        let total = header_end
            .checked_add(content_length)
            .ok_or_else(|| SipError::Malformed("stream message length overflows".into()))?;
        if total > frame_limit {
            return Err(SipError::Malformed(
                "SIP stream frame exceeds listener limit".into(),
            ));
        }
        if buffer.len() < total {
            break;
        }
        messages.push(buffer.drain(..total).collect());
    }
    if buffer.len() > frame_limit {
        return Err(SipError::Malformed(
            "SIP stream header exceeds listener limit".into(),
        ));
    }
    Ok(messages)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundMessage {
    pub data: Vec<u8>,
    pub peer: SocketAddr,
    pub transport: Transport,
}

#[derive(Debug, Clone)]
pub struct TransportHubConfig {
    pub udp_bind: Option<SocketAddr>,
    pub tcp_bind: Option<SocketAddr>,
    pub tls_bind: Option<SocketAddr>,
    pub ws_bind: Option<SocketAddr>,
    pub wss_bind: Option<SocketAddr>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub tls_reload_interval: Duration,
}

impl Default for TransportHubConfig {
    fn default() -> Self {
        Self {
            udp_bind: None,
            tcp_bind: None,
            tls_bind: None,
            ws_bind: None,
            wss_bind: None,
            tls_cert: None,
            tls_key: None,
            tls_reload_interval: Duration::from_secs(60),
        }
    }
}

type ConnectionMap = Arc<DashMap<(Transport, SocketAddr), mpsc::UnboundedSender<Vec<u8>>>>;

pub struct TransportHub {
    udp: Option<Arc<UdpTransport>>,
    tls_acceptor: Option<Arc<ReloadableTlsAcceptor>>,
    connections: ConnectionMap,
    udp_addr: Option<SocketAddr>,
    tcp_addr: Option<SocketAddr>,
    tls_addr: Option<SocketAddr>,
    ws_addr: Option<SocketAddr>,
    wss_addr: Option<SocketAddr>,
}

impl TransportHub {
    pub async fn bind(
        config: TransportHubConfig,
    ) -> Result<(Arc<Self>, mpsc::Receiver<InboundMessage>), SipError> {
        Self::bind_inner(config, None).await
    }

    /// A TLS-only listener with no UDP fallback and an explicit pre-handshake peer allowlist.
    pub async fn bind_tls_for_peers(
        bind: SocketAddr,
        cert: PathBuf,
        key: PathBuf,
        peers: HashSet<IpAddr>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<InboundMessage>), SipError> {
        if peers.is_empty() {
            return Err(SipError::Transport(
                "TLS peer allowlist must not be empty".into(),
            ));
        }
        let config = TransportHubConfig {
            tls_bind: Some(bind),
            tls_cert: Some(cert),
            tls_key: Some(key),
            ..Default::default()
        };
        Self::bind_inner(config, Some(Arc::new(peers))).await
    }

    async fn bind_inner(
        config: TransportHubConfig,
        tls_peers: Option<Arc<HashSet<IpAddr>>>,
    ) -> Result<(Arc<Self>, mpsc::Receiver<InboundMessage>), SipError> {
        let TransportHubConfig {
            udp_bind,
            tcp_bind,
            tls_bind,
            ws_bind,
            wss_bind,
            tls_cert,
            tls_key,
            tls_reload_interval,
        } = config;
        if udp_bind.is_none()
            && tcp_bind.is_none()
            && tls_bind.is_none()
            && ws_bind.is_none()
            && wss_bind.is_none()
        {
            return Err(SipError::Transport(
                "at least one SIP transport bind address is required".into(),
            ));
        }
        let udp = match udp_bind {
            Some(addr) => Some(Arc::new(UdpTransport::bind(addr).await?)),
            None => None,
        };
        let udp_addr = match &udp {
            Some(transport) => Some(transport.local_addr()?),
            None => None,
        };
        let (tcp_listener, tcp_addr) = match tcp_bind {
            Some(addr) => {
                let listener = TcpListener::bind(addr).await?;
                let local = listener.local_addr()?;
                (Some(listener), Some(local))
            }
            None => (None, None),
        };
        let tls_acceptor = if tls_bind.is_some() || wss_bind.is_some() {
            let cert = tls_cert.ok_or_else(|| {
                SipError::Transport("tls_cert is required when tls_bind/wss_bind is set".into())
            })?;
            let key = tls_key.ok_or_else(|| {
                SipError::Transport("tls_key is required when tls_bind/wss_bind is set".into())
            })?;
            Some(Arc::new(ReloadableTlsAcceptor::from_files(cert, key)?))
        } else {
            None
        };
        let (tls_listener, tls_addr) = match tls_bind {
            Some(addr) => {
                let listener = TcpListener::bind(addr).await?;
                let local = listener.local_addr()?;
                (Some(listener), Some(local))
            }
            None => (None, None),
        };
        let (ws_listener, ws_addr) = match ws_bind {
            Some(addr) => {
                let listener = TcpListener::bind(addr).await?;
                let local = listener.local_addr()?;
                (Some(listener), Some(local))
            }
            None => (None, None),
        };
        let (wss_listener, wss_addr) = match wss_bind {
            Some(addr) => {
                let listener = TcpListener::bind(addr).await?;
                let local = listener.local_addr()?;
                (Some(listener), Some(local))
            }
            None => (None, None),
        };
        let (inbound_tx, inbound_rx) = mpsc::channel(1024);
        let connections: ConnectionMap = Arc::new(DashMap::new());
        let hub = Arc::new(Self {
            udp: udp.clone(),
            tls_acceptor: tls_acceptor.clone(),
            connections: connections.clone(),
            udp_addr,
            tcp_addr,
            tls_addr,
            ws_addr,
            wss_addr,
        });

        if let Some(udp) = udp {
            let inbound_tx = inbound_tx.clone();
            tokio::spawn(async move {
                loop {
                    match udp.recv().await {
                        Ok((data, peer)) => {
                            let message = InboundMessage {
                                data,
                                peer,
                                transport: Transport::Udp,
                            };
                            if inbound_tx.send(message).await.is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "UDP recv failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            });
        }

        if let Some(listener) = tcp_listener {
            let connections = connections.clone();
            let inbound_tx = inbound_tx.clone();
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            spawn_connection(
                                stream,
                                peer,
                                Transport::Tcp,
                                connections.clone(),
                                inbound_tx.clone(),
                                None,
                            );
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "TCP accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }

        if let Some(acceptor) = tls_acceptor.clone() {
            let reload_every = tls_reload_interval.max(Duration::from_millis(100));
            let inbound_tx = inbound_tx.clone();
            tokio::spawn(async move {
                let mut reload = tokio::time::interval(reload_every);
                reload.tick().await;
                loop {
                    tokio::select! {
                        _ = inbound_tx.closed() => return,
                        _ = reload.tick() => {}
                    }
                    match acceptor.reload_if_changed() {
                        Ok(true) => tracing::info!("TLS certificate reloaded"),
                        Ok(false) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "TLS certificate reload failed")
                        }
                    }
                }
            });
        }

        if let (Some(listener), Some(acceptor)) = (tls_listener, tls_acceptor.clone()) {
            let connections = connections.clone();
            let inbound_tx = inbound_tx.clone();
            let peer_slots = Arc::new(tokio::sync::Semaphore::new(32));
            tokio::spawn(async move {
                loop {
                    let accepted = tokio::select! {
                        _ = inbound_tx.closed() => return,
                        result = listener.accept() => result,
                    };
                    match accepted {
                        Ok((stream, peer)) => {
                            if tls_peers
                                .as_ref()
                                .is_some_and(|peers| !peers.contains(&peer.ip()))
                            {
                                continue;
                            }
                            let permit = if tls_peers.is_some() {
                                let Ok(permit) = peer_slots.clone().try_acquire_owned() else {
                                    continue;
                                };
                                Some(permit)
                            } else {
                                None
                            };
                            let _ = stream.set_nodelay(true);
                            let acceptor = acceptor.clone();
                            let connections = connections.clone();
                            let inbound_tx = inbound_tx.clone();
                            tokio::spawn(async move {
                                let secured = async {
                                    if permit.is_some() {
                                        tokio::time::timeout(
                                            Duration::from_secs(5),
                                            acceptor.accept(stream),
                                        )
                                        .await
                                        .map_err(|_| {
                                            SipError::Transport("TLS handshake timed out".into())
                                        })?
                                    } else {
                                        acceptor.accept(stream).await
                                    }
                                };
                                let result = tokio::select! {
                                    _ = inbound_tx.closed() => return,
                                    result = secured => result,
                                };
                                match result {
                                    Ok(tls_stream) => spawn_connection(
                                        tls_stream,
                                        peer,
                                        Transport::Tls,
                                        connections,
                                        inbound_tx,
                                        permit,
                                    ),
                                    Err(error) => {
                                        tracing::warn!(error = %error, %peer, "TLS handshake failed");
                                    }
                                }
                            });
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "TLS accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }

        if let Some(listener) = ws_listener {
            let connections = connections.clone();
            let inbound_tx = inbound_tx.clone();
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            let connections = connections.clone();
                            let inbound_tx = inbound_tx.clone();
                            tokio::spawn(async move {
                                match accept_async(stream).await {
                                    Ok(ws) => spawn_ws_connection(
                                        ws,
                                        peer,
                                        Transport::Ws,
                                        connections,
                                        inbound_tx,
                                    ),
                                    Err(error) => {
                                        tracing::warn!(error = %error, %peer, "WebSocket handshake failed");
                                    }
                                }
                            });
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "WS accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }

        if let (Some(listener), Some(acceptor)) = (wss_listener, tls_acceptor.clone()) {
            let connections = connections.clone();
            let inbound_tx = inbound_tx.clone();
            tokio::spawn(async move {
                loop {
                    match listener.accept().await {
                        Ok((stream, peer)) => {
                            let _ = stream.set_nodelay(true);
                            let acceptor = acceptor.clone();
                            let connections = connections.clone();
                            let inbound_tx = inbound_tx.clone();
                            tokio::spawn(async move {
                                match acceptor.accept(stream).await {
                                    Ok(tls_stream) => match accept_async(tls_stream).await {
                                        Ok(ws) => spawn_ws_connection(
                                            ws,
                                            peer,
                                            Transport::Ws,
                                            connections,
                                            inbound_tx,
                                        ),
                                        Err(error) => {
                                            tracing::warn!(error = %error, %peer, "WSS WebSocket handshake failed");
                                        }
                                    },
                                    Err(error) => {
                                        tracing::warn!(error = %error, %peer, "WSS TLS handshake failed");
                                    }
                                }
                            });
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, "WSS accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            });
        }

        Ok((hub, inbound_rx))
    }

    pub fn udp_addr(&self) -> Option<SocketAddr> {
        self.udp_addr
    }

    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_addr
    }

    pub fn tls_addr(&self) -> Option<SocketAddr> {
        self.tls_addr
    }

    pub fn ws_addr(&self) -> Option<SocketAddr> {
        self.ws_addr
    }

    pub fn wss_addr(&self) -> Option<SocketAddr> {
        self.wss_addr
    }

    pub fn reload_tls_if_changed(&self) -> Result<bool, SipError> {
        match &self.tls_acceptor {
            Some(acceptor) => acceptor.reload_if_changed(),
            None => Ok(false),
        }
    }

    pub async fn send(&self, bytes: &[u8], target: SocketAddr) -> Result<(), SipError> {
        for transport in [Transport::Tls, Transport::Tcp, Transport::Ws] {
            if let Some(sender) = self.connections.get(&(transport, target)) {
                return sender
                    .send(bytes.to_vec())
                    .map_err(|_| SipError::Transport(format!("connection to {target} is closed")));
            }
        }
        if let Some(udp) = &self.udp {
            return udp.send(bytes, target).await;
        }
        Err(SipError::Transport(format!(
            "no transport available for {target}"
        )))
    }
}

fn spawn_connection<S>(
    stream: S,
    peer: SocketAddr,
    transport: Transport,
    connections: ConnectionMap,
    inbound_tx: mpsc::Sender<InboundMessage>,
    peer_slot: Option<tokio::sync::OwnedSemaphorePermit>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let key = (transport, peer);
    connections.insert(key, write_tx);
    let writer_connections = connections.clone();
    tokio::spawn(async move {
        while let Some(bytes) = write_rx.recv().await {
            if write_half.write_all(&bytes).await.is_err() {
                break;
            }
        }
        let _ = write_half.shutdown().await;
        writer_connections.remove(&key);
    });
    let reader_connections = connections;
    tokio::spawn(async move {
        let frame_limit = if peer_slot.is_some() {
            64 * 1024
        } else {
            usize::MAX
        };
        let _peer_slot = peer_slot;
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = tokio::select! {
                _ = inbound_tx.closed() => break,
                result = read_half.read(&mut chunk) => result,
            };
            match read {
                Ok(0) => break,
                Ok(n) => {
                    buffer.extend_from_slice(&chunk[..n]);
                    match split_sip_messages_limited(&mut buffer, frame_limit) {
                        Ok(messages) => {
                            for data in messages {
                                let message = InboundMessage {
                                    data,
                                    peer,
                                    transport,
                                };
                                if inbound_tx.send(message).await.is_err() {
                                    reader_connections.remove(&key);
                                    return;
                                }
                            }
                        }
                        Err(error) => {
                            tracing::warn!(error = %error, %peer, "malformed SIP stream message");
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        reader_connections.remove(&key);
    });
}

fn spawn_ws_connection<S>(
    ws: WebSocketStream<S>,
    peer: SocketAddr,
    transport: Transport,
    connections: ConnectionMap,
    inbound_tx: mpsc::Sender<InboundMessage>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut sink, mut stream) = ws.split();
    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let key = (transport, peer);
    connections.insert(key, write_tx);
    let writer_connections = connections.clone();
    tokio::spawn(async move {
        while let Some(bytes) = write_rx.recv().await {
            if sink.send(Message::Binary(bytes)).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
        writer_connections.remove(&key);
    });
    let reader_connections = connections;
    tokio::spawn(async move {
        loop {
            let data = match stream.next().await {
                Some(Ok(Message::Binary(data))) => data,
                Some(Ok(Message::Text(text))) => text.into_bytes(),
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => continue,
                Some(Err(error)) => {
                    tracing::warn!(error = %error, %peer, "WebSocket receive failed");
                    break;
                }
            };
            let message = InboundMessage {
                data,
                peer,
                transport,
            };
            if inbound_tx.send(message).await.is_err() {
                break;
            }
        }
        reader_connections.remove(&key);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_sip_messages_handles_partial_bodies_and_compact_length() {
        let first = b"REGISTER sip:server SIP/2.0\r\nContent-Length: 4\r\n\r\nbody";
        let second = b"OPTIONS sip:server SIP/2.0\r\nl: 0\r\n\r\n";
        let mut buffer = Vec::new();
        buffer.extend_from_slice(first);
        buffer.extend_from_slice(&second[..20]);
        let messages = split_sip_messages(&mut buffer).expect("split");
        assert_eq!(messages, vec![first.to_vec()]);
        assert!(!buffer.is_empty());

        buffer.extend_from_slice(&second[20..]);
        let messages = split_sip_messages(&mut buffer).expect("split rest");
        assert_eq!(messages, vec![second.to_vec()]);
        assert!(buffer.is_empty());
    }

    #[test]
    fn split_sip_messages_rejects_invalid_content_length() {
        let mut buffer = b"INVITE sip:server SIP/2.0\r\nContent-Length: nope\r\n\r\n".to_vec();
        assert!(matches!(
            split_sip_messages(&mut buffer),
            Err(SipError::Malformed(_))
        ));
    }
}
