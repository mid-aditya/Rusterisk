use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use pbx_api::{CallController, WsConfig, WsServer};
use pbx_core::registry::Registry;
use pbx_media::codec::mulaw_encode;
use pbx_sip::message::{new_branch, parse_message, uri_user, Method, SipMessage};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use serde_json::{json, Value};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::mpsc;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

type WsClient = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rusterisk-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn setup_handler(sound_dir: Option<PathBuf>) -> Arc<SipHandler> {
    let (registry, _events) = Registry::new();
    Arc::new(
        SipHandler::new(
            registry,
            loopback(5060),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        )
        .with_dialplan_options(DialplanOptions {
            default_context: "default".to_string(),
            sound_dir,
            recordings_dir: None,
        }),
    )
}

async fn start_ws(
    handler: Arc<SipHandler>,
) -> (
    SocketAddr,
    mpsc::UnboundedReceiver<Outbound>,
    tokio::task::JoinHandle<()>,
) {
    let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
    let controller = Arc::new(CallController::new(handler, outbound_tx));
    let server = WsServer::with_controller(WsConfig::default(), controller);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("ws listener");
    let addr = listener.local_addr().expect("ws addr");
    let task = server.serve_listener(listener);
    (addr, outbound_rx, task)
}

async fn connect_ws(addr: SocketAddr) -> WsClient {
    let url = format!("ws://{addr}/ws");
    let (stream, _) = connect_async(&url).await.expect("websocket connect");
    stream
}

async fn send_request(client: &mut WsClient, request: Value) -> Value {
    client
        .send(WsMessage::Text(request.to_string()))
        .await
        .expect("send ws request");
    loop {
        let message = timeout(Duration::from_secs(2), client.next())
            .await
            .expect("ws response timeout")
            .expect("ws stream ended")
            .expect("ws read");
        if let WsMessage::Text(text) = message {
            return serde_json::from_str(&text).expect("response json");
        }
    }
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
}

async fn next_outbound(rx: &mut mpsc::UnboundedReceiver<Outbound>) -> (SocketAddr, SipMessage) {
    let item = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("outbound timeout")
        .expect("outbound channel");
    let message = parse_message(&item.bytes).expect("outbound parse");
    (item.addr, message)
}

fn register_user(handler: &SipHandler, user: &str, peer: SocketAddr) {
    let raw = format!(
        "REGISTER sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:{user}@localhost>;tag=reg-{user}\r\n\
         To: <sip:{user}@localhost>\r\n\
         Call-ID: reg-{user}\r\n\
         CSeq: 1 REGISTER\r\n\
         Contact: <sip:{user}@{peer}>\r\n\
         Expires: 300\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = handler.handle(raw.as_bytes(), peer);
    assert!(out.iter().any(|item| parse_message(&item.bytes)
        .ok()
        .is_some_and(|msg| msg.status_code() == Some(200))));
}

fn sdp(port: u16) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP 0\r\n"
    )
}

fn response_from_request(
    request: &SipMessage,
    status: u16,
    reason: &str,
    to_tag: Option<&str>,
    contact: &str,
    body: &str,
) -> Vec<u8> {
    let via = request.header("Via").unwrap_or("");
    let from = request.header("From").unwrap_or("");
    let call_id = request.header("Call-ID").unwrap_or("");
    let cseq = request.header("CSeq").unwrap_or("1 INVITE");
    let to_base = request.header("To").unwrap_or("");
    let to = match to_tag {
        Some(tag) if !to_base.contains(";tag=") => format!("{to_base};tag={tag}"),
        _ => to_base.to_string(),
    };
    let content = if body.is_empty() {
        "Content-Length: 0\r\n\r\n".to_string()
    } else {
        format!(
            "Content-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    };
    format!(
        "SIP/2.0 {status} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <{contact}>\r\n{content}"
    )
    .into_bytes()
}

fn header_tag(msg: &SipMessage, header: &str) -> String {
    msg.header(header)
        .unwrap_or("")
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tag="))
        .map(|value| value.trim_end_matches('>').to_string())
        .expect("tag parameter")
}

fn media_port(body: &str) -> u16 {
    body.lines()
        .find_map(|line| line.trim().strip_prefix("m=audio "))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|port| port.parse().ok())
        .expect("m=audio port")
}

fn rtp_pcmu_packet(sequence: u16, timestamp: u32, ssrc: u32, sample: i16) -> Vec<u8> {
    let mut packet = Vec::with_capacity(12 + 160);
    packet.push(0x80);
    packet.push(0);
    packet.extend_from_slice(&sequence.to_be_bytes());
    packet.extend_from_slice(&timestamp.to_be_bytes());
    packet.extend_from_slice(&ssrc.to_be_bytes());
    packet.extend_from_slice(&[mulaw_encode(sample); 160]);
    packet
}

async fn collect_n(socket: &UdpSocket, count: usize) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    let mut buffer = [0u8; 512];
    while packets.len() < count {
        let received = timeout(Duration::from_secs(1), socket.recv_from(&mut buffer)).await;
        let Ok(Ok((len, _))) = received else {
            break;
        };
        packets.push(buffer[..len].to_vec());
    }
    packets
}

async fn originate_call(
    client: &mut WsClient,
    outbound: &mut mpsc::UnboundedReceiver<Outbound>,
    handler: &SipHandler,
    peer: SocketAddr,
    audio: &UdpSocket,
) -> (String, u16, String) {
    let response = send_request(
        client,
        json!({"id":"orig","command":"originate","from":"alice","to":"bob"}),
    )
    .await;
    assert_eq!(response["ok"], true, "originate response: {response}");
    let call_id = response["call_id"]
        .as_str()
        .expect("originate call_id")
        .to_string();
    let (addr, invite) = next_outbound(outbound).await;
    assert_eq!(addr, peer);
    assert_eq!(invite.method(), Some(&Method::Invite));
    assert_eq!(
        uri_user(invite.request_uri().expect("uri")).as_deref(),
        Some("bob")
    );
    let local_tag = header_tag(&invite, "From");
    let relay_port = media_port(&String::from_utf8_lossy(&invite.body));
    let answer = response_from_request(
        &invite,
        200,
        "OK",
        Some("bob-tag"),
        &format!("sip:bob@{peer}"),
        &sdp(audio.local_addr().expect("audio").port()),
    );
    let ack_out = parse_outbound(&handler.handle(&answer, peer));
    let (_, ack) = ack_out
        .iter()
        .find(|(_, msg)| msg.method() == Some(&Method::Ack))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("ACK for originated call");
    assert_eq!(ack.method(), Some(&Method::Ack));
    assert_eq!(header_tag(&ack, "To"), "bob-tag");
    (call_id, relay_port, local_tag)
}

fn bye_from_remote(peer: SocketAddr, call_id: &str, remote_tag: &str, local_tag: &str) -> Vec<u8> {
    format!(
        "BYE sip:rusterisk@127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:bob@{peer}>;tag={remote_tag}\r\n\
         To: <sip:alice@127.0.0.1:5060>;tag={local_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 2 BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
    .into_bytes()
}

#[tokio::test]
async fn websocket_originate_play_and_record_control_call() {
    let dir = temp_dir("ws-ctrl");
    let wav_path = dir.join("hello.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&wav_path, spec).expect("wav writer");
    for _ in 0..640 {
        writer.write_sample(1_000i16).expect("sample");
    }
    writer.finalize().expect("wav finalize");
    let rec_path = dir.join("control-rec.wav");

    let handler = setup_handler(Some(dir.clone()));
    let bob_peer = loopback(5800);
    register_user(&handler, "bob", bob_peer);
    let bob_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bob audio");
    let (ws_addr, mut outbound, _ws_task) = start_ws(handler.clone()).await;
    let mut client = connect_ws(ws_addr).await;

    let (call_id, relay_port, local_tag) =
        originate_call(&mut client, &mut outbound, &handler, bob_peer, &bob_audio).await;

    let play = send_request(
        &mut client,
        json!({"id":"play","command":"play","call_id":call_id,"file":"hello"}),
    )
    .await;
    assert_eq!(play["ok"], true, "play response: {play}");
    let packets = collect_n(&bob_audio, 4).await;
    assert_eq!(packets.len(), 4, "80 ms WAV yields four RTP frames");
    let expected = mulaw_encode(1_000);
    for packet in &packets {
        assert_eq!(packet[1] & 0x7F, 0, "PCMU payload type");
        assert!(packet[12..].iter().all(|&byte| byte == expected));
    }

    let record = send_request(
        &mut client,
        json!({
            "id":"rec",
            "command":"record",
            "call_id":call_id,
            "file": rec_path.display().to_string()
        }),
    )
    .await;
    assert_eq!(record["ok"], true, "record response: {record}");
    let relay_addr = SocketAddr::from(([127, 0, 0, 1], relay_port));
    for sequence in 0..5u16 {
        let packet = rtp_pcmu_packet(sequence, 160 * u32::from(sequence), 0x1234, 1_000);
        bob_audio
            .send_to(&packet, relay_addr)
            .await
            .expect("send RTP");
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    let bye = bye_from_remote(bob_peer, &call_id, "bob-tag", &local_tag);
    let out = parse_outbound(&handler.handle(&bye, bob_peer));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == bob_peer && msg.status_code() == Some(200)));
    tokio::time::sleep(Duration::from_millis(150)).await;

    let reader = hound::WavReader::open(&rec_path).expect("recording exists after BYE");
    assert_eq!(reader.spec().sample_rate, 8_000);
    let samples: Vec<i16> = reader
        .into_samples::<i16>()
        .collect::<Result<_, _>>()
        .expect("recording samples");
    assert!(
        samples.len() >= 800,
        "recorded control audio frames: {}",
        samples.len()
    );
    assert!(
        samples.iter().any(|&sample| sample != 0),
        "recording contains callee audio"
    );
}

#[tokio::test]
async fn websocket_bridge_connects_two_originated_calls() {
    let handler = setup_handler(None);
    let bob_peer = loopback(5800);
    let charlie_peer = loopback(5900);
    register_user(&handler, "bob", bob_peer);
    register_user(&handler, "charlie", charlie_peer);
    let bob_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bob audio");
    let charlie_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("charlie audio");
    let (ws_addr, mut outbound, _ws_task) = start_ws(handler.clone()).await;
    let mut client = connect_ws(ws_addr).await;

    let (call_a, relay_a, _) =
        originate_call(&mut client, &mut outbound, &handler, bob_peer, &bob_audio).await;
    let response_b = send_request(
        &mut client,
        json!({"id":"orig-b","command":"originate","from":"alice","to":"charlie"}),
    )
    .await;
    assert_eq!(response_b["ok"], true, "{response_b}");
    let call_b = response_b["call_id"].as_str().expect("call_b").to_string();
    let (addr_b, invite_b) = next_outbound(&mut outbound).await;
    assert_eq!(addr_b, charlie_peer);
    assert_eq!(invite_b.method(), Some(&Method::Invite));
    let relay_b = media_port(&String::from_utf8_lossy(&invite_b.body));
    let answer_b = response_from_request(
        &invite_b,
        200,
        "OK",
        Some("charlie-tag"),
        &format!("sip:charlie@{charlie_peer}"),
        &sdp(charlie_audio.local_addr().expect("audio").port()),
    );
    let _ = handler.handle(&answer_b, charlie_peer);

    let bridge = send_request(
        &mut client,
        json!({"id":"bridge","command":"bridge","call_id":call_a,"target_call_id":call_b}),
    )
    .await;
    assert_eq!(bridge["ok"], true, "bridge response: {bridge}");

    let outgoing = rtp_pcmu_packet(7, 1_120, 0xAAAA, 2_000);
    bob_audio
        .send_to(&outgoing, SocketAddr::from(([127, 0, 0, 1], relay_a)))
        .await
        .expect("send from bob");
    let received = collect_n(&charlie_audio, 1).await;
    assert_eq!(received.len(), 1, "charlie hears bob through the bridge");
    assert_eq!(received[0][12..], outgoing[12..], "payload forwarded");

    let reverse = rtp_pcmu_packet(9, 1_440, 0xBBBB, 3_000);
    charlie_audio
        .send_to(&reverse, SocketAddr::from(([127, 0, 0, 1], relay_b)))
        .await
        .expect("send from charlie");
    let received = collect_n(&bob_audio, 1).await;
    assert_eq!(received.len(), 1, "bob hears charlie through the bridge");
    assert_eq!(received[0][12..], reverse[12..], "payload forwarded");
}

#[tokio::test]
async fn websocket_hold_unhold_and_transfer_control_requests() {
    let handler = setup_handler(None);
    let bob_peer = loopback(5800);
    register_user(&handler, "bob", bob_peer);
    let bob_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bob audio");
    let (ws_addr, mut outbound, _ws_task) = start_ws(handler.clone()).await;
    let mut client = connect_ws(ws_addr).await;

    let (call_id, _relay_port, _local_tag) =
        originate_call(&mut client, &mut outbound, &handler, bob_peer, &bob_audio).await;

    let hold = send_request(
        &mut client,
        json!({"id":"hold","command":"hold","call_id":call_id}),
    )
    .await;
    assert_eq!(hold["ok"], true, "hold response: {hold}");
    let (addr, reinvite) = next_outbound(&mut outbound).await;
    assert_eq!(addr, bob_peer);
    assert_eq!(reinvite.method(), Some(&Method::Invite));
    assert_eq!(
        reinvite.header("CSeq"),
        Some("2 INVITE"),
        "in-dialog CSeq increments"
    );
    assert!(String::from_utf8_lossy(&reinvite.body).contains("a=inactive"));
    let hold_answer = response_from_request(
        &reinvite,
        200,
        "OK",
        Some("bob-tag"),
        &format!("sip:bob@{bob_peer}"),
        &sdp(41000),
    );
    let acks = parse_outbound(&handler.handle(&hold_answer, bob_peer));
    assert!(
        acks.iter()
            .any(|(_, msg)| msg.method() == Some(&Method::Ack)),
        "200 OK re-INVITE is ACKed"
    );

    let unhold = send_request(
        &mut client,
        json!({"id":"unhold","command":"unhold","call_id":call_id}),
    )
    .await;
    assert_eq!(unhold["ok"], true, "unhold response: {unhold}");
    let (_, reinvite) = next_outbound(&mut outbound).await;
    assert_eq!(reinvite.method(), Some(&Method::Invite));
    assert_eq!(reinvite.header("CSeq"), Some("3 INVITE"));
    assert!(String::from_utf8_lossy(&reinvite.body).contains("a=sendrecv"));
    let unhold_answer = response_from_request(
        &reinvite,
        200,
        "OK",
        Some("bob-tag"),
        &format!("sip:bob@{bob_peer}"),
        &sdp(41000),
    );
    let _ = handler.handle(&unhold_answer, bob_peer);

    let transfer = send_request(
        &mut client,
        json!({"id":"refer","command":"transfer","call_id":call_id,"target":"charlie"}),
    )
    .await;
    assert_eq!(transfer["ok"], true, "transfer response: {transfer}");
    let (addr, refer) = next_outbound(&mut outbound).await;
    assert_eq!(addr, bob_peer);
    assert_eq!(refer.method(), Some(&Method::Refer));
    assert_eq!(refer.header("CSeq"), Some("4 REFER"));
    let refer_to = refer.header("Refer-To").expect("Refer-To header");
    assert!(
        refer_to.contains("charlie"),
        "Refer-To names the transfer target: {refer_to}"
    );
    assert_eq!(refer.header("Refer-Sub"), Some("false"));
    let refer_answer = response_from_request(
        &refer,
        202,
        "Accepted",
        Some("bob-tag"),
        &format!("sip:bob@{bob_peer}"),
        "",
    );
    let out = handler.handle(&refer_answer, bob_peer);
    assert!(
        out.is_empty(),
        "REFER response is consumed by the control transaction"
    );
}

#[tokio::test]
async fn websocket_rejects_unknown_and_invalid_commands() {
    let handler = setup_handler(None);
    let (ws_addr, _outbound, _ws_task) = start_ws(handler).await;
    let mut client = connect_ws(ws_addr).await;
    let unknown = send_request(&mut client, json!({"id":"u1","command":"launch"})).await;
    assert_eq!(unknown["id"], "u1");
    assert_eq!(unknown["ok"], false);
    assert!(unknown["error"]
        .as_str()
        .unwrap_or("")
        .contains("unknown command"));
    client
        .send(WsMessage::Text("not-json".to_string()))
        .await
        .expect("send invalid");
    let message = timeout(Duration::from_secs(2), client.next())
        .await
        .expect("response timeout")
        .expect("stream")
        .expect("read");
    if let WsMessage::Text(text) = message {
        let invalid: Value = serde_json::from_str(&text).expect("json");
        assert_eq!(invalid["ok"], false);
        assert!(invalid["error"].as_str().unwrap_or("").contains("invalid"));
    } else {
        panic!("expected text response");
    }
}
