//! Skenario test T.38 → T.30 reception path.
//!
//! Cara jalan: `cargo test -p pbx-fax --test t38_reception`
//!
//! S1: HDLC DIS roundtrip (encode → decode)
//! S2: Receiver PhaseA/B — DIS → DCS + negosiasi modulasi
//! S3: Training + single-page — TCF → CFR, EOP → MCF, DCN → Idle
//! S4: Multi-page — MPS → MCF + DIS (kembali PhaseB)
//! S5: `FaxSession::handle_udptl_packet` — empty / garbage / DIS valid
//! S6: UDPTL loopback — kirim IFP antar socket, decode di sisi lawan
//! S7: Gateway — `handle_incoming_call` registrasi sesi + routing aktif

use pbx_fax::udptl::UdptlEvent;
use pbx_fax::{
    FaxGateway, FaxGatewayConfig, FaxSession, FaxSessionConfig, FaxSessionId, HdlcFrame,
    StationRole, T30Capabilities, T30Command, T30Phase, T30Session, UdptlConfig, UdptlTransport,
};
use std::sync::Arc;
use uuid::Uuid;

// ---- helpers ----

fn dis_bytes() -> Vec<u8> {
    let mut f = HdlcFrame::new_command(
        T30Command::DIS,
        &T30Capabilities::default_transmitter().to_bytes(),
    );
    f.encode().to_vec()
}

fn temp_session_config() -> FaxSessionConfig {
    let mut c = FaxSessionConfig::default();
    c.output_path = std::env::temp_dir()
        .join(format!("rusterisk-fax-{}", Uuid::new_v4()))
        .to_string_lossy()
        .to_string();
    c
}

async fn new_session(udptl: Arc<UdptlTransport>) -> FaxSession {
    FaxSession::new(
        FaxSessionId::new(),
        Uuid::new_v4(),
        temp_session_config(),
        udptl,
    )
    .await
    .unwrap()
}

// ---- S1: HDLC roundtrip ----

#[test]
fn s1_hdlc_dis_roundtrip() {
    let mut f = HdlcFrame::new_command(T30Command::DIS, &[0x01, 0x02, 0x03]);
    let enc = f.encode();
    assert!(enc.starts_with(&[0x7E]));
    assert!(enc.ends_with(&[0x7E]));
    let d = HdlcFrame::decode(&enc).expect("decode");
    assert_eq!(d.command(), Some(T30Command::DIS));
    assert_eq!(d.params(), &[0x01, 0x02, 0x03]);
}

// ---- S2: DIS → DCS ----

#[test]
fn s2_receiver_answers_dis_with_dcs() {
    let mut s = T30Session::new(StationRole::Receiver);
    assert_eq!(s.phase, T30Phase::PhaseA);
    let dis = HdlcFrame::new_command(
        T30Command::DIS,
        &T30Capabilities::default_transmitter().to_bytes(),
    );
    let resp = s.process_hdlc(dis);
    assert!(!resp.is_empty());
    assert_eq!(resp[0].command(), Some(T30Command::DCS));
    assert_eq!(s.phase, T30Phase::PhaseB);
    assert!(s.remote_caps.is_some());
    assert!(s.negotiated_modulation.is_some());
}

// ---- S3: TCF → CFR, EOP → MCF, DCN → Idle ----

#[test]
fn s3_training_and_single_page_flow() {
    let mut s = T30Session::new(StationRole::Receiver);
    // Bawa ke PhaseC eksplisit (pub field) — DCS sudah dikirim di S2,
    // training TCF datang via kanal modulasi, di level HDLC diwakili frame TCF.
    s.phase = T30Phase::PhaseC;
    let tcf = HdlcFrame::new_command(T30Command::TCF, &[]);
    let resp = s.process_hdlc(tcf);
    assert_eq!(resp.len(), 1);
    assert_eq!(resp[0].command(), Some(T30Command::CFR));

    // PhaseD: EOP → MCF + PhaseE
    s.phase = T30Phase::PhaseD;
    let eop = HdlcFrame::new_command(T30Command::EOP, &[]);
    let resp = s.process_hdlc(eop);
    assert!(resp.iter().any(|f| f.command() == Some(T30Command::MCF)));
    assert_eq!(s.phase, T30Phase::PhaseE);

    // PhaseE: DCN → Idle / complete
    let dcn = HdlcFrame::new_command(T30Command::DCN, &[]);
    s.process_hdlc(dcn);
    assert_eq!(s.phase, T30Phase::Idle);
    assert!(s.is_complete());
}

// ---- S4: multi-page MPS ----

#[test]
fn s4_mps_returns_to_phase_b_with_dis() {
    let mut s = T30Session::new(StationRole::Receiver);
    s.phase = T30Phase::PhaseD;
    let mps = HdlcFrame::new_command(T30Command::MPS, &[]);
    let resp = s.process_hdlc(mps);
    assert!(resp.iter().any(|f| f.command() == Some(T30Command::MCF)));
    assert!(resp.iter().any(|f| f.command() == Some(T30Command::DIS)));
    assert_eq!(s.phase, T30Phase::PhaseB);
    assert_eq!(s.current_page, 1);
}

// ---- S5: handle_udptl_packet ----

#[tokio::test]
async fn s5_handle_udptl_packet_empty_garbage_dis() {
    let (t, _rx) = UdptlTransport::new(UdptlConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        ..UdptlConfig::default()
    })
    .await
    .unwrap();
    let s = new_session(Arc::new(t)).await;

    // empty → Ok, no panic
    s.handle_udptl_packet(&[]).await.unwrap();
    // garbage → Ok, no panic (decode fail path)
    s.handle_udptl_packet(&[0x00, 0x01, 0x02]).await.unwrap();
    // flag-less junk → Ok
    s.handle_udptl_packet(&[0x7E, 0x01]).await.unwrap();
    // valid DIS → Ok (respon DCS gagal kirim tanpa peer, tapi di-swallow jadi Ok)
    s.handle_udptl_packet(&dis_bytes()).await.unwrap();
}

// ---- S6: UDPTL loopback ----

#[tokio::test]
async fn s6_udptl_loopback_carries_ifp() {
    let (a, _rx_a) = UdptlTransport::new(UdptlConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        ..UdptlConfig::default()
    })
    .await
    .unwrap();
    let (b, mut rx_b) = UdptlTransport::new(UdptlConfig {
        bind_addr: "127.0.0.1:0".parse().unwrap(),
        ..UdptlConfig::default()
    })
    .await
    .unwrap();
    let addr_b = b.local_addr().unwrap();
    a.connect(addr_b).await.unwrap();

    let payload = dis_bytes();
    a.send_ifp(&payload, 0).await.unwrap();

    // Tunggu event PacketReceived di sisi B, lalu decode HDLC-nya.
    let data = tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while let Some(ev) = rx_b.recv().await {
            if let UdptlEvent::PacketReceived { data, .. } = ev {
                return data;
            }
        }
        unreachable!()
    })
    .await
    .expect("timeout menunggu paket UDPTL")
    .to_vec();
    assert_eq!(data, payload);
    let frame = HdlcFrame::decode(&data).expect("decode HDLC dari UDPTL");
    assert_eq!(frame.command(), Some(T30Command::DIS));
}

// ---- S7: gateway incoming call ----

#[tokio::test]
async fn s7_gateway_handle_incoming_call_registers_session() {
    let mut cfg = FaxGatewayConfig::default();
    cfg.udptl.bind_addr = "127.0.0.1:0".parse().unwrap();
    cfg.default_session_config.output_path = std::env::temp_dir()
        .join(format!("rusterisk-gw-{}", Uuid::new_v4()))
        .to_string_lossy()
        .to_string();
    let (gw, _rx) = FaxGateway::new(cfg).await.unwrap();
    gw.start().await;
    let call_id = Uuid::new_v4();
    let sid = gw
        .handle_incoming_call(call_id, "1001".to_string(), "127.0.0.1:9".parse().unwrap())
        .await
        .unwrap();
    assert_eq!(gw.active_sessions().len(), 1);
    assert!(gw.active_sessions().iter().any(|s| s.id() == sid));
    gw.stop().await;
}
