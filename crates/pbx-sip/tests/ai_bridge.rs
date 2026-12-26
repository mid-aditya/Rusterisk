use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use pbx_ai_bridge::{AiBridge, SessionConfig, SttClient, SttConfig, TtsClient, TtsConfig};
use pbx_core::accounts::EndpointStore;
use pbx_core::events::Event;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_media::codec::mulaw_encode;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn setup_ai(
    dialplan_text: &str,
) -> (
    SipHandler,
    broadcast::Receiver<Event>,
    Arc<AiBridge>,
    mpsc::UnboundedReceiver<Outbound>,
) {
    let (registry, events) = Registry::new();
    let accounts = EndpointStore::new();
    accounts
        .add_endpoint(Endpoint::new("ep-alice").with_aor("alice"))
        .expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
    let dialplan = Parser::new(dialplan_text.to_string())
        .parse()
        .expect("dialplan parses");
    let bridge = Arc::new(AiBridge::new(
        SttClient::new(SttConfig::default()),
        TtsClient::new(TtsConfig::default()),
        SessionConfig::default(),
    ));
    let (out_tx, out_rx) = mpsc::unbounded_channel();
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
    .with_dialplan(dialplan)
    .with_dialplan_options(DialplanOptions {
        default_context: "internal".to_string(),
        sound_dir: None,
        recordings_dir: None,
    })
    .with_ai_bridge(bridge.clone(), None, true)
    .with_outbound_tx(out_tx);
    (handler, events, bridge, out_rx)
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

fn answer_from_request(request: &pbx_sip::SipMessage, to_tag: &str, body: &str) -> Vec<u8> {
    let via = request.header("Via").unwrap_or("");
    let from = request.header("From").unwrap_or("");
    let call_id = request.header("Call-ID").unwrap_or("");
    let cseq = request.header("CSeq").unwrap_or("1 INVITE");
    let to_base = request.header("To").unwrap_or("");
    let to = if to_base.contains(";tag=") {
        to_base.to_string()
    } else {
        format!("{to_base};tag={to_tag}")
    };
    format!(
        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:bob@127.0.0.1:5060>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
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

fn make_invite(caller: SocketAddr, target: &str, call_id: &str, body: &str) -> Vec<u8> {
    format!(
        "INVITE sip:{target}@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:{target}@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn header_tag(msg: &pbx_sip::SipMessage, header: &str) -> String {
    msg.header(header)
        .unwrap_or("")
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tag="))
        .map(|value| value.trim_end_matches('>').to_string())
        .expect("tag parameter")
}

fn make_bye(peer: SocketAddr, call_id: &str, from_tag: &str, to_tag: &str, cseq: u32) -> Vec<u8> {
    format!(
        "BYE sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag={from_tag}\r\n\
         To: <sip:900@localhost>;tag={to_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
    .into_bytes()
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

async fn drain_audio(socket: &UdpSocket) {
    let mut buffer = [0u8; 512];
    while timeout(Duration::from_millis(80), socket.recv_from(&mut buffer))
        .await
        .is_ok()
    {}
}

#[tokio::test]
async fn dialplan_ai_plays_tts_and_streams_caller_audio_to_stt() {
    let dialplan = r#"
[internal]
exten => 900,1,AI(say=Hello, listen=on, language=en-US)
"#;
    let (handler, mut events, bridge, _out_rx) = setup_ai(dialplan);
    let caller = loopback(5900);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "900", "call-ai", &offer), caller)
            .await,
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK");
    let relay_audio = loopback(media_port(&String::from_utf8_lossy(&ok.body)));

    for sequence in 0..3u16 {
        caller_audio
            .send_to(
                &rtp_pcmu_packet(sequence, u32::from(sequence) * 160, 0x1122_3344, 5_000),
                relay_audio,
            )
            .await
            .expect("send caller RTP");
    }

    let packets = collect_n(&caller_audio, 2).await;
    assert!(
        !packets.is_empty(),
        "AI greeting TTS audio should be played to the caller"
    );
    for packet in &packets {
        assert_eq!(packet[1] & 0x7F, 0, "PCMU payload type");
        assert_eq!(packet.len(), 12 + 160);
        assert!(
            packet[12..].iter().any(|&byte| byte != packet[12]),
            "synthetic TTS tone should not be constant/silent"
        );
    }

    let transcript = timeout(Duration::from_secs(3), async {
        loop {
            match events.recv().await {
                Ok(Event::AiTranscript {
                    call_id,
                    session_id,
                    text,
                    is_final,
                    confidence,
                }) if call_id == "call-ai" && is_final => {
                    assert!(!session_id.is_empty());
                    assert!(confidence > 0.0);
                    return text;
                }
                Ok(_) => continue,
                Err(error) => panic!("event bus closed: {error}"),
            }
        }
    })
    .await
    .expect("AI transcript event");
    assert_eq!(transcript, "Mock transcript");
    assert_eq!(bridge.sessions().len(), 1, "AI session stays active");

    let server_tag = header_tag(&ok, "To");
    let bye = make_bye(caller, "call-ai", "caller-tag", &server_tag, 2);
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));

    timeout(Duration::from_secs(2), async {
        while !bridge.sessions().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AI session ends on BYE");
}

#[tokio::test]
async fn ai_barge_in_stops_tts_playback() {
    let dialplan = r#"
[internal]
exten => 900,1,AI(say=Hello this is a long synthetic greeting from Rusterisk, listen=on)
"#;
    let (handler, mut events, bridge, _out_rx) = setup_ai(dialplan);
    let caller = loopback(5902);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "900", "call-barge", &offer), caller)
            .await,
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK");
    let relay_audio = loopback(media_port(&String::from_utf8_lossy(&ok.body)));

    let packets = collect_n(&caller_audio, 1).await;
    assert!(!packets.is_empty(), "TTS greeting should start playing");

    caller_audio
        .send_to(&rtp_pcmu_packet(0, 0, 0x5566_7788, 5_000), relay_audio)
        .await
        .expect("send barge-in RTP");

    let interrupted_session = timeout(Duration::from_secs(2), async {
        loop {
            match events.recv().await {
                Ok(Event::AiInterrupted {
                    call_id,
                    session_id,
                }) if call_id == "call-barge" => return session_id,
                Ok(_) => continue,
                Err(error) => panic!("event bus closed: {error}"),
            }
        }
    })
    .await
    .expect("AI interrupted event");
    assert!(!interrupted_session.is_empty());
    assert_eq!(
        bridge.sessions().len(),
        1,
        "barge-in keeps AI session alive"
    );

    drain_audio(&caller_audio).await;
    let mut buffer = [0u8; 512];
    assert!(
        timeout(
            Duration::from_millis(200),
            caller_audio.recv_from(&mut buffer)
        )
        .await
        .is_err(),
        "TTS playback must stop after barge-in"
    );

    let server_tag = header_tag(&ok, "To");
    let bye = make_bye(caller, "call-barge", "caller-tag", &server_tag, 2);
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[tokio::test]
async fn ai_transfer_bridges_caller_to_registered_target() {
    let dialplan = r#"
[internal]
exten => 900,1,AI(say=Hi, listen=on, transfer=bob, transfer_on=Mock transcript)
"#;
    let (handler, _events, bridge, mut out_rx) = setup_ai(dialplan);
    let bob_peer = loopback(5901);
    register_user(&handler, "bob", bob_peer);
    let bob_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bob audio");
    let caller = loopback(5902);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out = parse_outbound(
        &handler
            .handle_with_media(
                &make_invite(caller, "900", "call-ai-transfer", &offer),
                caller,
            )
            .await,
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK");
    let caller_relay_audio = loopback(media_port(&String::from_utf8_lossy(&ok.body)));
    drain_audio(&caller_audio).await;

    for sequence in 0..2u16 {
        caller_audio
            .send_to(
                &rtp_pcmu_packet(sequence, u32::from(sequence) * 160, 0x1122_3344, 5_000),
                caller_relay_audio,
            )
            .await
            .expect("send caller RTP");
    }

    let invite_out = timeout(Duration::from_secs(3), out_rx.recv())
        .await
        .expect("AI transfer INVITE timeout")
        .expect("outbound channel open");
    let invite = parse_message(&invite_out.bytes).expect("transfer INVITE parses");
    assert_eq!(invite.method(), Some(&Method::Invite));
    assert_eq!(invite_out.addr, bob_peer);
    assert!(invite.request_uri().unwrap_or("").contains("sip:bob@"));
    let callee_relay_audio = loopback(media_port(&String::from_utf8_lossy(&invite.body)));

    let bob_sdp = sdp(bob_audio.local_addr().expect("bob addr").port());
    let response = answer_from_request(&invite, "bob-tag", &bob_sdp);
    let ack_out = parse_outbound(&handler.handle_with_media(&response, bob_peer).await);
    assert!(ack_out
        .iter()
        .any(|(addr, msg)| *addr == bob_peer && msg.method() == Some(&Method::Ack)));
    assert!(
        ack_out.iter().all(|(addr, _)| *addr == bob_peer),
        "transfer response is ACKed, not forwarded to the caller"
    );

    timeout(Duration::from_secs(2), async {
        while !bridge.sessions().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("AI session ends when transferred");
    drain_audio(&caller_audio).await;

    caller_audio
        .send_to(
            &rtp_pcmu_packet(5, 0, 0x1111_2222, 4_000),
            caller_relay_audio,
        )
        .await
        .expect("send caller RTP after transfer");
    let mut buffer = [0u8; 512];
    let (len, _) = timeout(Duration::from_secs(1), bob_audio.recv_from(&mut buffer))
        .await
        .expect("bob RTP timeout")
        .expect("bob RTP recv");
    assert!(len >= 12 + 160);
    assert_eq!(buffer[12], mulaw_encode(4_000));

    bob_audio
        .send_to(
            &rtp_pcmu_packet(9, 0, 0x3333_4444, 3_000),
            callee_relay_audio,
        )
        .await
        .expect("send bob RTP");
    let (len, _) = timeout(Duration::from_secs(1), caller_audio.recv_from(&mut buffer))
        .await
        .expect("caller RTP timeout")
        .expect("caller RTP recv");
    assert!(len >= 12 + 160);
    assert_eq!(buffer[12], mulaw_encode(3_000));

    let server_tag = header_tag(&ok, "To");
    let bye = make_bye(caller, "call-ai-transfer", "caller-tag", &server_tag, 2);
    let bye_out = parse_outbound(&handler.handle(&bye, caller));
    assert!(bye_out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(bye_out
        .iter()
        .any(|(addr, msg)| *addr == bob_peer && msg.method() == Some(&Method::Bye)));
}
