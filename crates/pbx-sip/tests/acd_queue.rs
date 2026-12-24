use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use pbx_acd::{
    AcEngine, Agent, AgentConfig, AgentId, AgentSkills, AgentState, CallQueue, CdrBatch, MohConfig,
    MusicOnHold, QueueConfig, QueueId, RouteStrategy,
};
use pbx_core::accounts::EndpointStore;
use pbx_core::registry::Registry;
use pbx_core::{Aor, Endpoint};
use pbx_dialplan::Parser;
use pbx_media::codec::mulaw_encode;
use pbx_sip::message::{new_branch, parse_message, uri_user, Method};
use pbx_sip::{DialplanOptions, Outbound, SipHandler};
use tokio::net::UdpSocket;
use tokio::time::timeout;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn build_acd(agents: &[(&str, &str, AgentState)]) -> Arc<AcEngine> {
    let moh = MusicOnHold::new(MohConfig::default());
    let (cdr_batch, _cdr_rx) = CdrBatch::new(10, Duration::from_secs(30));
    let engine = AcEngine::new(moh, cdr_batch);
    let queue_id = QueueId::new();
    let (queue, _queue_rx) = CallQueue::new(QueueConfig {
        id: queue_id,
        name: "support".to_string(),
        strategy: RouteStrategy::RoundRobin,
        max_size: 10,
        timeout_secs: 60,
        ..Default::default()
    });
    engine.add_queue(Arc::new(queue));
    for (name, extension, state) in agents {
        let config = AgentConfig {
            id: AgentId::new(),
            name: name.to_string(),
            extension: extension.to_string(),
            skills: AgentSkills::new(),
            max_concurrent_calls: 1,
            wrap_up_time_secs: 30,
            queues: vec![queue_id],
        };
        let agent = Arc::new(Agent::new(config));
        agent.set_state(state.clone());
        engine.add_agent(agent);
    }
    Arc::new(engine)
}

fn setup(dialplan_text: &str, acd: Arc<AcEngine>) -> SipHandler {
    let (registry, _events) = Registry::new();
    let accounts = EndpointStore::new();
    let mut alice = Endpoint::new("ep-alice").with_aor("alice");
    alice.context = Some("internal".to_string());
    accounts.add_endpoint(alice).expect("alice endpoint");
    accounts
        .add_aor(Aor::new("alice", "ep-alice"))
        .expect("alice aor");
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
    .with_dialplan_options(DialplanOptions {
        default_context: "internal".to_string(),
        sound_dir: None,
        recordings_dir: None,
    })
    .with_acd(acd)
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
        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:agent@127.0.0.1:5060>\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn error_from_request(
    request: &pbx_sip::SipMessage,
    code: u16,
    reason: &str,
    to_tag: &str,
) -> Vec<u8> {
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
        "SIP/2.0 {code} {reason}\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContent-Length: 0\r\n\r\n"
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
         To: <sip:agent@localhost>;tag={to_tag}\r\n\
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

fn agent_by_ext(acd: &AcEngine, extension: &str) -> Arc<Agent> {
    acd.agents()
        .into_iter()
        .find(|agent| agent.extension() == extension)
        .expect("configured agent")
}

#[tokio::test]
async fn queue_routes_two_agents_round_robin() {
    let dialplan = r#"
[internal]
exten => 500,1,Queue(support)
"#;
    let acd = build_acd(&[
        ("Alice", "1001", AgentState::Available),
        ("Bob", "1002", AgentState::Available),
    ]);
    let handler = setup(dialplan, acd.clone());
    let caller = loopback(5700);
    let agent1 = loopback(5800);
    let agent2 = loopback(5900);
    register_user(&handler, "1001", agent1);
    register_user(&handler, "1002", agent2);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");

    for (index, expected) in ["1001", "1002", "1001"].iter().enumerate() {
        let call_id = format!("queue-call-{}", index + 1);
        let agent_addr = if *expected == "1001" { agent1 } else { agent2 };
        let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
        let out = parse_outbound(
            &handler
                .handle_with_media(&make_invite(caller, "500", &call_id, &offer), caller)
                .await,
        );
        let (forwarded_addr, forwarded) = out
            .iter()
            .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
            .map(|(addr, msg)| (*addr, msg.clone()))
            .expect("forwarded INVITE to agent");
        assert_eq!(
            forwarded_addr,
            agent_addr,
            "call {} must ring agent {}",
            index + 1,
            expected
        );
        assert_eq!(
            uri_user(forwarded.request_uri().expect("request uri")).as_deref(),
            Some(*expected),
            "agent extension is the INVITE target"
        );
        assert_eq!(
            agent_by_ext(&acd, expected).state(),
            AgentState::Ringing,
            "selected agent is ringing"
        );
        let queue = acd.queue_by_name("support").expect("support queue");
        assert_eq!(
            queue.waiting_count(),
            1,
            "call waits while agent is ringing"
        );

        let agent_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("agent audio");
        let answer = sdp(agent_audio.local_addr().expect("addr").port(), "0", "");
        let ok = answer_from_request(&forwarded, "agent-tag", &answer);
        let out = parse_outbound(&handler.handle_with_media(&ok, agent_addr).await);
        let ok_to_caller = out
            .iter()
            .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
            .map(|(_, msg)| msg.clone())
            .expect("200 OK forwarded to caller");
        assert_eq!(
            agent_by_ext(&acd, expected).state(),
            AgentState::OnCall,
            "agent is marked on call after answering"
        );
        assert_eq!(
            queue.waiting_count(),
            0,
            "answered call is dequeued from waiting list"
        );
        assert_eq!(queue.stats().calls_answered, (index + 1) as u64);

        if index == 0 {
            let relay_port = media_port(&String::from_utf8_lossy(&ok_to_caller.body));
            let relay_addr = SocketAddr::from(([127, 0, 0, 1], relay_port));
            let packet = rtp_pcmu_packet(0, 0, 0x1234, 1_000);
            caller_audio
                .send_to(&packet, relay_addr)
                .await
                .expect("send RTP to relay");
            let mut buffer = [0u8; 512];
            let received =
                timeout(Duration::from_secs(1), agent_audio.recv_from(&mut buffer)).await;
            assert!(received.is_ok(), "agent receives bridged media from caller");
        }

        let server_tag = header_tag(&ok_to_caller, "To");
        let bye = make_bye(caller, &call_id, "caller-tag", &server_tag, 2);
        let out = parse_outbound(&handler.handle_with_media(&bye, caller).await);
        assert!(out
            .iter()
            .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
        assert_eq!(
            agent_by_ext(&acd, expected).state(),
            AgentState::Available,
            "agent returns to available after BYE"
        );
    }
}

#[tokio::test]
async fn queue_rejects_when_no_agent_available() {
    let dialplan = r#"
[internal]
exten => 500,1,Queue(support)
"#;
    let acd = build_acd(&[("Alice", "1001", AgentState::Paused("break".to_string()))]);
    let handler = setup(dialplan, acd.clone());
    let caller = loopback(5700);
    register_user(&handler, "1001", loopback(5800));
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "500", "call-no-agent", &offer), caller)
            .await,
    );
    assert!(
        out.iter().any(|(_, msg)| msg.status_code() == Some(503)),
        "queue with no available agent rejects with 503"
    );
    let queue = acd.queue_by_name("support").expect("support queue");
    assert_eq!(queue.waiting_count(), 0, "rejected call is not left queued");
    assert_eq!(queue.stats().calls_answered, 0);
}

#[tokio::test]
async fn queue_releases_agent_when_agent_rejects() {
    let dialplan = r#"
[internal]
exten => 500,1,Queue(support)
"#;
    let acd = build_acd(&[("Alice", "1001", AgentState::Available)]);
    let handler = setup(dialplan, acd.clone());
    let caller = loopback(5700);
    let agent = loopback(5800);
    register_user(&handler, "1001", agent);
    let caller_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("caller audio");
    let offer = sdp(caller_audio.local_addr().expect("addr").port(), "0", "");
    let out = parse_outbound(
        &handler
            .handle_with_media(&make_invite(caller, "500", "call-reject", &offer), caller)
            .await,
    );
    let forwarded = out
        .iter()
        .find(|(_, msg)| msg.is_request() && msg.method() == Some(&Method::Invite))
        .map(|(_, msg)| msg.clone())
        .expect("forwarded INVITE to agent");
    let busy = error_from_request(&forwarded, 486, "Busy Here", "agent-tag");
    let out = parse_outbound(&handler.handle_with_media(&busy, agent).await);
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(486)));
    assert_eq!(
        agent_by_ext(&acd, "1001").state(),
        AgentState::Available,
        "agent is released after rejecting the call"
    );
    let queue = acd.queue_by_name("support").expect("support queue");
    assert_eq!(queue.waiting_count(), 0);
    assert_eq!(queue.stats().calls_answered, 0);
}
