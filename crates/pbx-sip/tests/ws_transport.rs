use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, Stream, StreamExt};
use pbx_core::registry::Registry;
use pbx_core::Transport;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{SipHandler, TransportHub, TransportHubConfig};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::net::{TcpStream, UdpSocket};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Message;
use tokio_tungstenite::{client_async, connect_async};

fn temp_dir() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "rusterisk-r302-{}-{}-{}",
        std::process::id(),
        nonce,
        fastrand::u64(..)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_cert_pair(cert_path: &Path, key_path: &Path) -> CertificateDer<'static> {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("self-signed");
    let der = certified.cert.der().clone();
    std::fs::write(cert_path, certified.cert.pem()).expect("write cert");
    std::fs::write(key_path, certified.signing_key.serialize_pem()).expect("write key");
    der
}

fn handler_for(hub: &TransportHub) -> SipHandler {
    let (registry, _events) = Registry::new();
    let bind_addr = hub
        .udp_addr()
        .or_else(|| hub.ws_addr())
        .or_else(|| hub.wss_addr())
        .expect("bind addr");
    SipHandler::new(
        registry,
        bind_addr,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
}

fn register_request(call_id: &str) -> String {
    format!(
        "REGISTER sip:localhost SIP/2.0\r\n\
         Via: SIP/2.0/WS bob@ws-client;branch={branch}\r\n\
         From: <sip:bob@localhost>;tag=reg-bob\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:bob@ws-client>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
}

fn invite_request(caller: SocketAddr, call_id: &str) -> String {
    format!(
        "INVITE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
}

async fn read_ws_sip<S>(ws: &mut S) -> Vec<u8>
where
    S: Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let message = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("websocket read timeout")
            .expect("websocket stream ended")
            .expect("websocket error");
        match message {
            Message::Binary(data) => return data,
            Message::Text(text) => return text.into_bytes(),
            Message::Close(_) => panic!("websocket closed"),
            _ => continue,
        }
    }
}

#[tokio::test]
async fn ws_transport_register_and_invite_forward_use_ws() {
    let (hub, mut inbound) = TransportHub::bind(TransportHubConfig {
        udp_bind: Some("127.0.0.1:0".parse().unwrap()),
        ws_bind: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .expect("bind ws hub");
    let handler = handler_for(&hub);
    let ws_addr = hub.ws_addr().expect("ws addr");
    let (mut ws, _response) = connect_async(format!("ws://{ws_addr}/"))
        .await
        .expect("ws connect");

    ws.send(Message::Text(register_request("reg-ws")))
        .await
        .expect("send ws register");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("register timeout")
        .expect("register message");
    assert_eq!(message.transport, Transport::Ws);
    let bob_peer = message.peer;
    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let response = out.first().expect("register response");
    hub.send(&response.bytes, response.addr)
        .await
        .expect("send ws response");
    let response_bytes = read_ws_sip(&mut ws).await;
    assert_eq!(
        parse_message(&response_bytes).unwrap().status_code(),
        Some(200)
    );

    let udp = UdpSocket::bind("127.0.0.1:0").await.expect("udp bind");
    let caller = udp.local_addr().expect("caller addr");
    udp.send_to(
        invite_request(caller, "call-ws-fwd").as_bytes(),
        hub.udp_addr().expect("udp addr"),
    )
    .await
    .expect("send invite");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("invite timeout")
        .expect("invite message");
    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let forwarded = out
        .iter()
        .find(|outbound| {
            outbound.addr == bob_peer
                && parse_message(&outbound.bytes)
                    .ok()
                    .is_some_and(|msg| msg.method() == Some(&Method::Invite))
        })
        .expect("forwarded invite to WS callee")
        .clone();
    let forwarded_msg = parse_message(&forwarded.bytes).expect("parse forwarded");
    assert!(forwarded_msg
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/WS "));
    hub.send(&forwarded.bytes, forwarded.addr)
        .await
        .expect("send forwarded invite");
    let invite_on_ws = read_ws_sip(&mut ws).await;
    let parsed = parse_message(&invite_on_ws).expect("parse ws invite");
    assert_eq!(parsed.method(), Some(&Method::Invite));
    assert!(parsed
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/WS "));
}

#[tokio::test]
async fn wss_transport_register_and_invite_forward_use_secure_ws() {
    let dir = temp_dir();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let cert_der = write_cert_pair(&cert, &key);
    let (hub, mut inbound) = TransportHub::bind(TransportHubConfig {
        udp_bind: Some("127.0.0.1:0".parse().unwrap()),
        wss_bind: Some("127.0.0.1:0".parse().unwrap()),
        tls_cert: Some(cert),
        tls_key: Some(key),
        ..Default::default()
    })
    .await
    .expect("bind wss hub");
    let handler = handler_for(&hub);
    let wss_addr = hub.wss_addr().expect("wss addr");
    let tcp = TcpStream::connect(wss_addr).await.expect("tcp connect");

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der).expect("add root cert");
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let server_name = ServerName::try_from("localhost").expect("server name");
    let tls_stream = connector
        .connect(server_name, tcp)
        .await
        .expect("tls handshake");
    let url = format!("ws://localhost:{}/", wss_addr.port());
    let request = url.as_str().into_client_request().expect("ws request");
    let (mut ws, _response) = client_async(request, tls_stream)
        .await
        .expect("wss handshake");

    ws.send(Message::Text(register_request("reg-wss")))
        .await
        .expect("send wss register");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("register timeout")
        .expect("register message");
    assert_eq!(message.transport, Transport::Ws);
    let bob_peer = message.peer;
    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let response = out.first().expect("register response");
    hub.send(&response.bytes, response.addr)
        .await
        .expect("send wss response");
    let response_bytes = read_ws_sip(&mut ws).await;
    assert_eq!(
        parse_message(&response_bytes).unwrap().status_code(),
        Some(200)
    );

    let udp = UdpSocket::bind("127.0.0.1:0").await.expect("udp bind");
    let caller = udp.local_addr().expect("caller addr");
    udp.send_to(
        invite_request(caller, "call-wss-fwd").as_bytes(),
        hub.udp_addr().expect("udp addr"),
    )
    .await
    .expect("send invite");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("invite timeout")
        .expect("invite message");
    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let forwarded = out
        .iter()
        .find(|outbound| {
            outbound.addr == bob_peer
                && parse_message(&outbound.bytes)
                    .ok()
                    .is_some_and(|msg| msg.method() == Some(&Method::Invite))
        })
        .expect("forwarded invite to WSS callee")
        .clone();
    let forwarded_msg = parse_message(&forwarded.bytes).expect("parse forwarded");
    assert!(forwarded_msg
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/WS "));
    hub.send(&forwarded.bytes, forwarded.addr)
        .await
        .expect("send forwarded invite");
    let invite_on_wss = read_ws_sip(&mut ws).await;
    let parsed = parse_message(&invite_on_wss).expect("parse wss invite");
    assert_eq!(parsed.method(), Some(&Method::Invite));
    assert!(parsed
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/WS "));

    let _ = std::fs::remove_dir_all(&dir);
}
