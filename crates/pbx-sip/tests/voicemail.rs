use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pbx_core::accounts::EndpointStore;
use pbx_core::model::SubscriptionState;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_media::codec::mulaw_encode;
use pbx_sip::message::{new_branch, parse_message, Method};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use pbx_voicemail::{Mailbox, VoicemailStore};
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

fn setup(store: Option<Arc<VoicemailStore>>) -> SipHandler {
    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    let mut alice = Endpoint::new("ep-alice").with_aor("alice");
    alice.context = Some("internal".to_string());
    accounts.add_endpoint(alice).expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
    let dialplan = Parser::new(
        r#"
[internal]
exten => 900,1,Voicemail(1000)
"#
        .to_string(),
    )
    .parse()
    .expect("dialplan parses");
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
    });
    match store {
        Some(store) => handler.with_voicemail(store),
        None => handler,
    }
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, pbx_sip::SipMessage)> {
    out.iter()
        .map(|item| (item.addr, parse_message(&item.bytes).expect("outbound SIP")))
        .collect()
}

fn header_tag(msg: &pbx_sip::SipMessage, header: &str) -> String {
    msg.header(header)
        .unwrap_or("")
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tag="))
        .map(str::to_string)
        .expect("header tag")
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

fn make_invite(caller: SocketAddr, call_id: &str, body: &str) -> Vec<u8> {
    format!(
        "INVITE sip:900@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: \"Alice\" <sip:alice@localhost>;tag=caller-tag\r\n\
         To: <sip:900@localhost>\r\n\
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

fn make_bye(peer: SocketAddr, call_id: &str, from_tag: &str, to_tag: &str, cseq: u32) -> Vec<u8> {
    format!(
        "BYE sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: \"Alice\" <sip:alice@localhost>;tag={from_tag}\r\n\
         To: <sip:900@localhost>;tag={to_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
    .into_bytes()
}

fn make_info(
    peer: SocketAddr,
    call_id: &str,
    from_tag: &str,
    to_tag: &str,
    cseq: u32,
    digit: &str,
) -> Vec<u8> {
    let body = format!("Signal={digit}\r\nDuration=160\r\n");
    format!(
        "INFO sip:127.0.0.1:5060 SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: \"Alice\" <sip:alice@localhost>;tag={from_tag}\r\n\
         To: <sip:900@localhost>;tag={to_tag}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} INFO\r\n\
         Max-Forwards: 70\r\n\
         Content-Type: application/dtmf-relay\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len(),
        branch = new_branch()
    )
    .into_bytes()
}

fn make_subscribe(
    peer: SocketAddr,
    call_id: &str,
    cseq: u32,
    expires: u32,
    event: &str,
) -> Vec<u8> {
    format!(
        "SUBSCRIBE sip:1000@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {peer};branch={branch}\r\n\
         From: <sip:1000@localhost>;tag=sub-tag\r\n\
         To: <sip:1000@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: {cseq} SUBSCRIBE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:1000@{peer}>\r\n\
         Event: {event}\r\n\
         Expires: {expires}\r\n\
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

struct AnsweredCall {
    ok: pbx_sip::SipMessage,
    relay: SocketAddr,
    caller_audio: UdpSocket,
}

async fn invite_voicemail(handler: &SipHandler, caller: SocketAddr, call_id: &str) -> AnsweredCall {
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, call_id, &offer), caller)
            .await,
    );
    assert!(
        out.iter().any(|(_, msg)| msg.status_code() == Some(100)),
        "voicemail sends 100 Trying"
    );
    let ok = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("local voicemail 200 OK");
    let relay_port = media_port(&String::from_utf8_lossy(&ok.body));
    AnsweredCall {
        ok,
        relay: SocketAddr::from(([127, 0, 0, 1], relay_port)),
        caller_audio,
    }
}

async fn send_caller_audio(call: &AnsweredCall, frames: u16, sample: i16) {
    for seq in 0..frames {
        let packet = rtp_pcmu_packet(seq, 160 * u32::from(seq), 0x1234, sample);
        call.caller_audio
            .send_to(&packet, call.relay)
            .await
            .expect("send RTP");
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
}

#[tokio::test]
async fn voicemail_answers_plays_greeting_and_finalizes_on_bye() {
    let dir = temp_dir("vm-bye");
    let store = Arc::new(VoicemailStore::open(&dir).expect("store"));
    store
        .create_mailbox(Mailbox::new("1000", "Alice"))
        .expect("mailbox");
    let handler = setup(Some(store.clone()));
    let caller = loopback(5900);
    let call = invite_voicemail(&handler, caller, "call-vm-bye").await;

    let packets = collect_n(&call.caller_audio, 2).await;
    assert!(!packets.is_empty(), "greeting/beep is played to caller");

    send_caller_audio(&call, 6, 1_200).await;
    let server_tag = header_tag(&call.ok, "To");
    let bye = make_bye(caller, "call-vm-bye", "caller-tag", &server_tag, 2);
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));

    let messages = store.messages("1000", false).expect("messages");
    assert_eq!(messages.len(), 1, "hanging up saves the voicemail");
    let message = &messages[0];
    assert_eq!(message.caller, "alice");
    assert_eq!(message.caller_name.as_deref(), Some("Alice"));
    assert!(message.is_new());
    assert!(message.duration_ms >= 100);
    let wav = store.recording("1000", message.id).expect("wav");
    assert!(wav.starts_with(b"RIFF"));
    let summary = store.mwi_summary("1000").expect("summary");
    assert_eq!(summary.new_messages, 1);
    assert!(summary.waiting);

    // A second BYE is harmless and does not duplicate the message.
    let out = parse_outbound(&handler.handle(&bye, caller));
    assert!(out.is_empty() || out.iter().all(|(_, msg)| msg.status_code().is_some()));
    assert_eq!(store.messages("1000", false).expect("messages").len(), 1);
    std::fs::remove_dir_all(dir).expect("remove temp");
}

#[tokio::test]
async fn voicemail_dtmf_menu_saves_discards_and_re_records_via_info() {
    let dir = temp_dir("vm-dtmf");
    let store = Arc::new(VoicemailStore::open(&dir).expect("store"));
    store
        .create_mailbox(Mailbox::new("1000", "Alice"))
        .expect("mailbox");
    let handler = setup(Some(store.clone()));
    let caller = loopback(5901);

    // Call 1: press 3 -> discard recording; BYE must not save anything.
    let discard = invite_voicemail(&handler, caller, "call-vm-discard").await;
    let server_tag = header_tag(&discard.ok, "To");
    send_caller_audio(&discard, 4, 900).await;
    let info = make_info(caller, "call-vm-discard", "caller-tag", &server_tag, 2, "3");
    let out = parse_outbound(&handler.handle(&info, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    let bye = make_bye(caller, "call-vm-discard", "caller-tag", &server_tag, 3);
    handler.handle(&bye, caller);
    assert!(store.messages("1000", false).expect("messages").is_empty());

    // Call 2: record, press 2 to re-record, then 1 to save before BYE.
    let call = invite_voicemail(&handler, caller, "call-vm-save").await;
    let server_tag = header_tag(&call.ok, "To");
    send_caller_audio(&call, 4, 500).await;
    let rerecord = make_info(caller, "call-vm-save", "caller-tag", &server_tag, 2, "2");
    let out = parse_outbound(&handler.handle(&rerecord, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    send_caller_audio(&call, 8, 1_500).await;
    let save = make_info(caller, "call-vm-save", "caller-tag", &server_tag, 3, "1");
    let out = parse_outbound(&handler.handle(&save, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));

    let messages = store.messages("1000", false).expect("messages");
    assert_eq!(messages.len(), 1, "INFO 1 saves the voicemail");
    assert!(
        messages[0].duration_ms <= 500,
        "re-record cleared earlier audio"
    );
    let saved_id = messages[0].id;
    let bye = make_bye(caller, "call-vm-save", "caller-tag", &server_tag, 4);
    handler.handle(&bye, caller);
    let messages = store.messages("1000", false).expect("messages");
    assert_eq!(messages.len(), 1, "BYE after save does not duplicate");
    assert_eq!(messages[0].id, saved_id);
    std::fs::remove_dir_all(dir).expect("remove temp");
}

#[tokio::test]
async fn mwi_subscribe_notifies_summary_and_unsubscribe_terminates() {
    let dir = temp_dir("vm-mwi");
    let store = Arc::new(VoicemailStore::open(&dir).expect("store"));
    store
        .create_mailbox(Mailbox::new("1000", "Alice"))
        .expect("mailbox");
    let handler = setup(Some(store.clone()));
    let watcher = loopback(5902);

    let subscribe = make_subscribe(watcher, "mwi-sub", 1, 300, "message-summary");
    let out = parse_outbound(&handler.handle(&subscribe, watcher));
    let ok = out
        .iter()
        .find(|(_, msg)| msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("SUBSCRIBE 200 OK");
    assert_eq!(ok.header("Expires"), Some("300"));
    let local_tag = header_tag(&ok, "To");
    let initial = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Notify))
        .map(|(_, msg)| msg.clone())
        .expect("initial NOTIFY");
    assert_eq!(initial.header("Event"), Some("message-summary"));
    assert_eq!(
        initial.header("Content-Type"),
        Some("application/simple-message-summary")
    );
    assert!(initial
        .header("Subscription-State")
        .unwrap_or("")
        .starts_with("active"));
    let body = String::from_utf8_lossy(&initial.body);
    assert!(body.contains("Messages-Waiting: no"));
    assert!(body.contains("Voice-Message: 0/0 (0/0)"));
    assert_eq!(header_tag(&initial, "From"), local_tag);

    // Persist the subscription in the core registry for other components.
    let subscription = handler
        .mwi_subscription("mwi-sub", &local_tag)
        .expect("registry subscription");
    assert_eq!(subscription.event, "message-summary");
    assert!(matches!(subscription.state, SubscriptionState::Active));

    store
        .save_message_from_samples("1000", "alice", None, &[100i16; 800])
        .expect("save");
    let out = parse_outbound(&handler.notify_mwi("1000"));
    let update = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Notify))
        .map(|(_, msg)| msg.clone())
        .expect("summary NOTIFY");
    let body = String::from_utf8_lossy(&update.body);
    assert!(body.contains("Messages-Waiting: yes"));
    assert!(body.contains("Voice-Message: 1/0 (0/0)"));

    let unsubscribe = make_subscribe(watcher, "mwi-sub", 2, 0, "message-summary");
    let out = parse_outbound(&handler.handle(&unsubscribe, watcher));
    let ok = out
        .iter()
        .find(|(_, msg)| msg.status_code() == Some(200))
        .expect("unsubscribe 200 OK");
    assert_eq!(ok.1.header("Expires"), Some("0"));
    let terminated = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Notify))
        .map(|(_, msg)| msg.clone())
        .expect("terminated NOTIFY");
    assert!(terminated
        .header("Subscription-State")
        .unwrap_or("")
        .starts_with("terminated"));
    assert!(handler.mwi_subscription("mwi-sub", &local_tag).is_none());
    assert!(handler.notify_mwi("1000").is_empty());

    let bad_event = make_subscribe(watcher, "mwi-bad", 1, 300, "presence");
    let out = parse_outbound(&handler.handle(&bad_event, watcher));
    assert_eq!(out.first().expect("response").1.status_code(), Some(489));
    std::fs::remove_dir_all(dir).expect("remove temp");
}

#[tokio::test]
async fn voicemail_route_without_store_returns_503_and_options_advertises_subscribe() {
    let handler = setup(None);
    let caller = loopback(5903);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port());
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "call-vm-none", &offer), caller)
            .await,
    );
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(503)));

    let options = format!(
        "OPTIONS sip:localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=opt-1\r\n\
         To: <sip:localhost>\r\n\
         Call-ID: opt-voicemail\r\n\
         CSeq: 1 OPTIONS\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    );
    let out = parse_outbound(&handler.handle(options.as_bytes(), caller));
    let resp = out.first().expect("OPTIONS response").1.clone();
    assert_eq!(resp.status_code(), Some(200));
    let allow = resp.header("Allow").unwrap_or("");
    assert!(allow.contains("SUBSCRIBE"));
    assert!(allow.contains("NOTIFY"));
}
