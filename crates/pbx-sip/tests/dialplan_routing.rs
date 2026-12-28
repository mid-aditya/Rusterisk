use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_media::codec::mulaw_encode;
use pbx_sip::ivr::{IvrChoice, IvrMenu, IvrStore};
use pbx_sip::message::{new_branch, parse_message, uri_user, Method};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use tokio::net::UdpSocket;
use tokio::time::timeout;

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

fn setup(dialplan_text: &str, options: DialplanOptions, alice_context: Option<&str>) -> SipHandler {
    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    let mut alice = Endpoint::new("ep-alice").with_aor("alice");
    alice.context = alice_context.map(str::to_string);
    accounts.add_endpoint(alice).expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
    accounts
        .add_endpoint(Endpoint::new("ep-bob").with_aor("bob"))
        .expect("bob endpoint");
    accounts
        .add_aor(Aor::new("bob", "ep-bob"))
        .expect("bob aor");
    let dialplan = Parser::new(dialplan_text.to_string())
        .parse()
        .expect("dialplan parses");
    SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_accounts(accounts)
    .with_dialplan(dialplan)
    .with_dialplan_options(options)
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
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

fn sdp(port: u16, formats: &str, extra: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 1 1 IN IP4 127.0.0.1\r\n\
         s=-\r\n\
         c=IN IP4 127.0.0.1\r\n\
         t=0 0\r\n\
         m=audio {port} RTP/AVP {formats}\r\n\
         {extra}\r\n"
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
         To: <sip:{target}@localhost>;tag={to_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch(),
        target = "callee"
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

#[tokio::test]
async fn dialplan_routes_invite_to_dial_destination() {
    let dialplan = r#"
[internal]
exten => 500,1,Set(DEST=bob)
same => n,Dial(SIP/${DEST},30)
"#;
    let handler = setup(dialplan, DialplanOptions::default(), Some("internal"));
    let caller = loopback(5700);
    let callee = loopback(5800);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "500", "call-dialplan", &offer), caller)
            .await,
    );
    let (forwarded_addr, forwarded) = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(addr, msg)| (*addr, msg.clone()))
        .expect("forwarded INVITE");
    assert_eq!(forwarded_addr, callee);
    assert_eq!(
        uri_user(forwarded.request_uri().expect("request uri")).as_deref(),
        Some("bob"),
        "dialplan Dial destination replaces the dialed user"
    );

    let answer = sdp(callee_audio.local_addr().expect("addr").port(), "0", "");
    let ok = answer_from_request(&forwarded, "callee-tag", &answer);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[tokio::test]
async fn dialplan_hangup_and_missing_extension_are_rejected() {
    let dialplan = r#"
[internal]
exten => 600,1,Hangup(17)
"#;
    let handler = setup(
        dialplan,
        DialplanOptions {
            default_context: "internal".to_string(),
            ..DialplanOptions::default()
        },
        None,
    );
    let caller = loopback(5700);
    let busy =
        parse_outbound(&handler.handle(&make_invite(caller, "600", "call-busy", ""), caller));
    assert!(
        busy.iter().any(|(_, msg)| msg.status_code() == Some(486)),
        "Hangup(17) maps to 486 Busy Here"
    );
    let missing =
        parse_outbound(&handler.handle(&make_invite(caller, "999", "call-missing", ""), caller));
    assert!(missing
        .iter()
        .any(|(_, msg)| msg.status_code() == Some(404)));
}

#[tokio::test]
async fn dialplan_answers_locally_with_playback_ivr() {
    let dir = temp_dir("ivr");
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
    writer.finalize().expect("finalize wav");
    let dialplan = r#"
[internal]
exten => 700,1,Answer()
same => n,Playback(hello)
"#;
    let handler = setup(
        dialplan,
        DialplanOptions {
            default_context: "internal".to_string(),
            sound_dir: Some(dir.clone()),
            recordings_dir: None,
        },
        None,
    );
    let caller = loopback(5700);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "700", "call-ivr", &offer), caller)
            .await,
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local 200 OK");
    assert!(String::from_utf8_lossy(&ok.body).contains("m=audio "));

    let packets = collect_n(&caller_audio, 4).await;
    assert_eq!(packets.len(), 4, "80 ms WAV plays as four 20 ms frames");
    let expected = mulaw_encode(1_000);
    for packet in &packets {
        assert_eq!(packet[1] & 0x7F, 0, "PCMU payload type");
        assert_eq!(packet.len(), 12 + 160);
        assert!(packet[12..].iter().all(|&byte| byte == expected));
    }

    let server_tag = header_tag(&ok, "To");
    let bye = make_bye(caller, "call-ivr", "caller-tag", &server_tag, 2);
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
}

#[tokio::test]
async fn r902_ivr_plays_greeting_and_switches_to_mapped_prompt_on_info() {
    let dir = temp_dir("r902-ivr");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    for (name, sample, frames) in [("greeting.wav", 1_000i16, 250), ("branch.wav", -2_000, 4)] {
        let mut writer = hound::WavWriter::create(dir.join(name), spec).expect("wav writer");
        for _ in 0..frames * 160 {
            writer.write_sample(sample).expect("sample");
        }
        writer.finalize().expect("finalize wav");
    }
    let ivr = Arc::new(IvrStore::open(dir.join("ivr.json"), &dir).expect("open IVR store"));
    let mut menu = IvrMenu {
        context: "internal".into(),
        extension: "902".into(),
        greeting: "greeting.wav".into(),
        choices: vec![IvrChoice {
            digit: '1',
            prompt: "branch.wav".into(),
        }],
    };
    let revision = ivr
        .publish(None, menu.clone(), "test".into())
        .expect("publish IVR menu")
        .active
        .expect("active IVR revision")
        .version
        .id;
    let handler = setup(
        "[internal]\nexten => 902,1,Hangup()",
        DialplanOptions::default(),
        Some("internal"),
    )
    .with_ivr(Arc::clone(&ivr));
    let caller = loopback(5700);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let call_id = "call-r902-ivr";
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "902", call_id, &offer), caller)
            .await,
    );
    let (_, ok) = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .expect("IVR answers locally");
    assert!(String::from_utf8_lossy(&ok.body).contains("m=audio "));

    let uri = ok
        .header("Contact")
        .expect("Contact")
        .trim_matches(['<', '>']);
    let from = ok.header("From").expect("From");
    let to = ok.header("To").expect("To");
    let request = |method: &str, cseq: u32, extra: &str, body: &str| {
        format!(
            "{method} {uri} SIP/2.0\r\n\
             Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
             From: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\n\
             CSeq: {cseq} {method}\r\nMax-Forwards: 70\r\n\
             {extra}Content-Length: {}\r\n\r\n{body}",
            body.len(),
            branch = new_branch(),
        )
    };
    handler.handle(request("ACK", 1, "", "").as_bytes(), caller);
    let assert_ok = |request: String| {
        let out = parse_outbound(&handler.handle(request.as_bytes(), caller));
        assert!(
            out.iter()
                .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)),
            "{request}"
        );
    };
    let pcmu_sample = |packet: &[u8]| {
        assert_eq!(packet.len(), 12 + 160);
        assert_eq!(packet[1] & 0x7f, 0, "PCMU payload type");
        let sample = packet[12];
        assert_eq!(&packet[12..], &[sample; 160]);
        sample
    };
    let greeting = mulaw_encode(1_000);
    let branch = mulaw_encode(-2_000);
    let packets = collect_n(&caller_audio, 1).await;
    assert_eq!(packets.len(), 1, "expected greeting RTP");
    assert_eq!(pcmu_sample(&packets[0]), greeting);

    assert_ok(request(
        "INFO",
        2,
        "Content-Type: application/dtmf\r\n",
        "9",
    ));
    let packets = collect_n(&caller_audio, 3).await;
    assert_eq!(packets.len(), 3, "greeting continues after unmapped digit");
    for packet in &packets {
        assert_eq!(pcmu_sample(packet), greeting);
    }

    menu.choices.clear();
    ivr.publish(Some(revision), menu, "test".into())
        .expect("publish menu without the branch");
    assert_ok(request(
        "INFO",
        3,
        "Content-Type: application/dtmf-relay\r\n",
        "Signal=1\r\nDuration=160\r\n",
    ));
    // Allow queued greeting packets, but require the pinned branch before the 5 s greeting ends.
    timeout(Duration::from_secs(1), async {
        loop {
            let packets = collect_n(&caller_audio, 1).await;
            let packet = packets.first().expect("expected RTP after mapped digit");
            let sample = pcmu_sample(packet);
            if sample == branch {
                break;
            }
            assert_eq!(sample, greeting);
        }
    })
    .await
    .expect("mapped digit interrupts the greeting with the original revision's branch");
    let packets = collect_n(&caller_audio, 3).await;
    assert_eq!(packets.len(), 3, "remaining branch RTP frames");
    for packet in &packets {
        assert_eq!(pcmu_sample(packet), branch);
    }

    assert_ok(request("BYE", 4, "", ""));
    std::fs::remove_dir_all(dir).expect("remove IVR fixtures");
}

#[tokio::test]
async fn dialplan_records_bridged_call() {
    let dir = temp_dir("record");
    let rec_path = dir.join("call-rec.wav");
    let rec_spec = rec_path.display().to_string().replace('\\', "/");
    let dialplan = format!(
        r#"
[internal]
exten => 800,1,Record({rec_spec})
same => n,Dial(SIP/bob,30)
"#
    );
    let handler = setup(
        &dialplan,
        DialplanOptions {
            default_context: "internal".to_string(),
            sound_dir: None,
            recordings_dir: None,
        },
        None,
    );
    let caller = loopback(5700);
    let callee = loopback(5800);
    register_user(&handler, "bob", callee);

    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let callee_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("callee audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "800", "call-record", &offer), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .expect("forwarded INVITE");
    let answer = sdp(callee_audio.local_addr().expect("addr").port(), "0", "");
    let ok = answer_from_request(&forwarded, "callee-tag", &answer);
    let out = parse_outbound(&handler.handle_with_media(&ok, callee).await);
    let ok_to_caller = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK to caller");
    let relay_port = media_port(&String::from_utf8_lossy(&ok_to_caller.body));
    let relay_addr = SocketAddr::from(([127, 0, 0, 1], relay_port));

    for seq in 0..5u16 {
        let packet = rtp_pcmu_packet(seq, 160 * u32::from(seq), 0x1234, 1_000);
        caller_audio
            .send_to(&packet, relay_addr)
            .await
            .expect("send RTP");
    }
    tokio::time::sleep(Duration::from_millis(150)).await;

    let server_tag = header_tag(&ok_to_caller, "To");
    let bye = make_bye(caller, "call-record", "caller-tag", &server_tag, 2);
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    tokio::time::sleep(Duration::from_millis(100)).await;

    let reader = hound::WavReader::open(&rec_path).expect("recording exists after BYE");
    assert_eq!(reader.spec().sample_rate, 8_000);
    let samples: Vec<i16> = reader
        .into_samples::<i16>()
        .collect::<Result<_, _>>()
        .expect("recording samples");
    assert!(samples.len() >= 800, "recorded caller audio frames");
    assert!(
        samples.iter().any(|&sample| sample != 0),
        "recording contains caller audio"
    );
}
