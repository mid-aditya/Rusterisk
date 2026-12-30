use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_core::registry::Registry;
use pbx_core::{Auth, AuthScheme, Transport};
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::tenant::TenantSip;
use pbx_sip::{
    split_sip_messages, ReloadableTlsAcceptor, SipHandler, TransportHub, TransportHubConfig,
};
use rustls::pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};

fn temp_dir() -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "rusterisk-r301-{}-{}-{}",
        std::process::id(),
        nonce,
        fastrand::u64(..)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn write_cert_pair(cert_path: &Path, key_path: &Path, extra_pem: &str) -> CertificateDer<'static> {
    let certified =
        rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).expect("self-signed");
    let der = certified.cert.der().clone();
    std::fs::write(cert_path, format!("{}{}", certified.cert.pem(), extra_pem))
        .expect("write cert");
    std::fs::write(key_path, certified.signing_key.serialize_pem()).expect("write key");
    der
}

fn handler_for(hub: &TransportHub) -> SipHandler {
    let (registry, _events) = Registry::new();
    let bind_addr = hub
        .udp_addr()
        .or_else(|| hub.tcp_addr())
        .or_else(|| hub.tls_addr())
        .expect("transport bind address");
    SipHandler::new(
        registry,
        bind_addr,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
}

fn register_request(peer: SocketAddr, transport: &str, call_id: &str) -> String {
    format!(
        "REGISTER sip:localhost SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {peer};branch={branch}\r\n\
         From: <sip:bob@localhost>;tag=reg-bob\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:bob@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
}

fn invite_request(caller: SocketAddr, transport: &str, call_id: &str) -> String {
    format!(
        "INVITE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/{transport} {caller};branch={branch}\r\n\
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

async fn read_sip_message<R: AsyncRead + Unpin>(reader: &mut R) -> Vec<u8> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = tokio::time::timeout(Duration::from_secs(2), reader.read(&mut chunk))
            .await
            .expect("read timeout")
            .expect("read");
        assert!(read > 0, "unexpected EOF");
        buffer.extend_from_slice(&chunk[..read]);
        let mut messages = split_sip_messages(&mut buffer).expect("split stream messages");
        if !messages.is_empty() {
            return messages.remove(0);
        }
    }
}

#[tokio::test]
async fn udp_transport_hub_roundtrips_datagram() {
    let (hub, mut inbound) = TransportHub::bind(TransportHubConfig {
        udp_bind: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .expect("bind udp hub");
    let server = hub.udp_addr().expect("udp addr");
    let client = UdpSocket::bind("127.0.0.1:0").await.expect("udp client");
    let client_addr = client.local_addr().expect("client addr");
    let request = b"OPTIONS sip:localhost SIP/2.0\r\nContent-Length: 0\r\n\r\n";
    client
        .send_to(request, server)
        .await
        .expect("send datagram");

    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("recv timeout")
        .expect("inbound message");
    assert_eq!(message.transport, Transport::Udp);
    assert_eq!(message.peer, client_addr);
    assert_eq!(message.data, request.to_vec());

    let reply = b"SIP/2.0 200 OK\r\nContent-Length: 0\r\n\r\n";
    hub.send(reply, message.peer).await.expect("send reply");
    let mut buffer = [0u8; 1024];
    let (read, from) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buffer))
        .await
        .expect("reply timeout")
        .expect("recv reply");
    assert_eq!(from, server);
    assert_eq!(&buffer[..read], &reply[..]);
}

#[test]
fn reloadable_tls_acceptor_reloads_changed_certificate() {
    let dir = temp_dir();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    write_cert_pair(&cert, &key, "");

    let acceptor = ReloadableTlsAcceptor::from_files(&cert, &key).expect("load TLS config");
    let first = acceptor.config();
    assert!(!acceptor.reload_if_changed().expect("unchanged"));

    write_cert_pair(&cert, &key, "\n");
    assert!(acceptor.reload_if_changed().expect("reload changed"));
    let second = acceptor.config();
    assert!(!Arc::ptr_eq(&first, &second));
    assert!(!acceptor
        .reload_if_changed()
        .expect("unchanged after reload"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tcp_transport_register_and_invite_forward_use_tcp() {
    let (hub, mut inbound) = TransportHub::bind(TransportHubConfig {
        udp_bind: Some("127.0.0.1:0".parse().unwrap()),
        tcp_bind: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .expect("bind hub");
    let handler = handler_for(&hub);

    let tcp_addr = hub.tcp_addr().expect("tcp addr");
    let mut bob = TcpStream::connect(tcp_addr).await.expect("tcp connect");
    let bob_peer = bob.local_addr().expect("local addr");

    bob.write_all(register_request(bob_peer, "TCP", "reg-tcp").as_bytes())
        .await
        .expect("write register");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("register timeout")
        .expect("register message");
    assert_eq!(message.transport, Transport::Tcp);
    assert_eq!(message.peer, bob_peer);

    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let response = out.first().expect("register response");
    hub.send(&response.bytes, response.addr)
        .await
        .expect("send response");
    let response_bytes = read_sip_message(&mut bob).await;
    assert_eq!(
        parse_message(&response_bytes).unwrap().status_code(),
        Some(200)
    );

    let udp = UdpSocket::bind("127.0.0.1:0").await.expect("udp bind");
    let caller = udp.local_addr().expect("caller addr");
    udp.send_to(
        invite_request(caller, "UDP", "call-tcp-fwd").as_bytes(),
        hub.udp_addr().expect("udp addr"),
    )
    .await
    .expect("send invite");

    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("invite timeout")
        .expect("invite message");
    assert_eq!(message.transport, Transport::Udp);
    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let forwarded = out
        .iter()
        .find(|outbound| {
            outbound.addr == bob_peer
                && parse_message(&outbound.bytes)
                    .ok()
                    .is_some_and(|msg| msg.method() == Some(&Method::Invite))
        })
        .expect("forwarded invite to TCP callee")
        .clone();
    let forwarded_msg = parse_message(&forwarded.bytes).expect("parse forwarded");
    assert!(forwarded_msg
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/TCP "));

    hub.send(&forwarded.bytes, forwarded.addr)
        .await
        .expect("send forwarded invite");
    let invite_on_tcp = read_sip_message(&mut bob).await;
    let parsed = parse_message(&invite_on_tcp).expect("parse tcp invite");
    assert_eq!(parsed.method(), Some(&Method::Invite));
    assert!(parsed
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/TCP "));
}

#[tokio::test]
async fn tenant_tls_checks_peer_before_handshake_and_never_falls_back_to_udp() {
    let dir = temp_dir();
    let cert = dir.join("tenant.pem");
    let key = dir.join("tenant-key.pem");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(write_cert_pair(&cert, &key, "")).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let client_config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let local = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let local_bind = SocketAddr::new(local, 0);
    let (denied, mut denied_in) = TransportHub::bind_tls_for_peers(
        local_bind,
        cert.clone(),
        key.clone(),
        ["192.0.2.5".parse().unwrap()].into(),
    )
    .await
    .unwrap();
    let tcp = TcpStream::connect(denied.tls_addr().unwrap())
        .await
        .unwrap();
    let rejected = tokio::time::timeout(
        Duration::from_secs(2),
        connector.connect(ServerName::try_from("localhost").unwrap(), tcp),
    )
    .await
    .unwrap();
    assert!(rejected.is_err());
    assert!(denied_in.try_recv().is_err());

    let (hub, mut inbound) =
        TransportHub::bind_tls_for_peers(local_bind, cert, key, [local].into())
            .await
            .unwrap();
    let bind = hub.tls_addr().unwrap();
    let tcp = TcpStream::connect(bind).await.unwrap();
    let peer = tcp.local_addr().unwrap();
    let mut client = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let handler = TenantSip::new(
        bind,
        local,
        local,
        [(
            "1001".into(),
            Auth::new("1001", "1001", "test-only-password").with_scheme(AuthScheme::Sha256),
        )],
    )
    .unwrap();
    let register = register_request(peer, "TLS", "tenant-reg").replace("sip:bob@", "sip:1001@");
    client.write_all(register.as_bytes()).await.unwrap();
    let packet = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(packet.transport, Transport::Tls);
    let out = handler.handle_tls_signaling(&packet.data, packet.peer);
    assert_eq!(out.len(), 1);
    hub.send(&out[0].bytes, out[0].addr).await.unwrap();
    let response = read_sip_message(&mut client).await;
    assert_eq!(parse_message(&response).unwrap().status_code(), Some(401));

    let udp = UdpSocket::bind(local_bind).await.unwrap();
    assert!(hub.udp_addr().is_none());
    assert!(hub
        .send(b"not UDP", udp.local_addr().unwrap())
        .await
        .is_err());
    client
        .write_all(b"OPTIONS sip:localhost SIP/2.0\r\nContent-Length: 65537\r\n\r\n")
        .await
        .unwrap();
    let mut buffer = [0; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buffer))
        .await
        .unwrap();
    assert!(matches!(closed, Ok(0) | Err(_)));
    assert!(inbound.try_recv().is_err());
    drop(inbound);
    drop(denied_in);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn tls_transport_register_and_invite_forward_use_tls() {
    let dir = temp_dir();
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let cert_der = write_cert_pair(&cert, &key, "");

    let (hub, mut inbound) = TransportHub::bind(TransportHubConfig {
        udp_bind: Some("127.0.0.1:0".parse().unwrap()),
        tls_bind: Some("127.0.0.1:0".parse().unwrap()),
        tls_cert: Some(cert),
        tls_key: Some(key),
        ..Default::default()
    })
    .await
    .expect("bind tls hub");
    let handler = handler_for(&hub);

    let tcp = TcpStream::connect(hub.tls_addr().expect("tls addr"))
        .await
        .expect("tcp connect");
    let bob_peer = tcp.local_addr().expect("local addr");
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
    let mut bob = connector
        .connect(server_name, tcp)
        .await
        .expect("tls handshake");

    bob.write_all(register_request(bob_peer, "TLS", "reg-tls").as_bytes())
        .await
        .expect("write tls register");
    let message = tokio::time::timeout(Duration::from_secs(2), inbound.recv())
        .await
        .expect("register timeout")
        .expect("register message");
    assert_eq!(message.transport, Transport::Tls);
    assert_eq!(message.peer, bob_peer);

    let out = handler.handle_transport(&message.data, message.peer, message.transport);
    let response = out.first().expect("register response");
    hub.send(&response.bytes, response.addr)
        .await
        .expect("send tls response");
    let response_bytes = read_sip_message(&mut bob).await;
    assert_eq!(
        parse_message(&response_bytes).unwrap().status_code(),
        Some(200)
    );

    let udp = UdpSocket::bind("127.0.0.1:0").await.expect("udp bind");
    let caller = udp.local_addr().expect("caller addr");
    udp.send_to(
        invite_request(caller, "UDP", "call-tls-fwd").as_bytes(),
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
        .expect("forwarded invite to TLS callee")
        .clone();
    let forwarded_msg = parse_message(&forwarded.bytes).expect("parse forwarded");
    assert!(forwarded_msg
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/TLS "));
    hub.send(&forwarded.bytes, forwarded.addr)
        .await
        .expect("send forwarded tls invite");
    let invite_on_tls = read_sip_message(&mut bob).await;
    let parsed = parse_message(&invite_on_tls).expect("parse tls invite");
    assert_eq!(parsed.method(), Some(&Method::Invite));
    assert!(parsed
        .header("Via")
        .unwrap_or("")
        .starts_with("SIP/2.0/TLS "));

    let _ = std::fs::remove_dir_all(&dir);
}
