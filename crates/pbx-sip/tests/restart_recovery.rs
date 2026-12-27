use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::SystemTime;

use pbx_acd::{DialogRecord, Store};
use pbx_core::events::Event;
use pbx_core::model::{CallState, ContactBinding, Transport};
use pbx_core::registry::Registry;
use pbx_sip::message::{new_branch, parse_message};
use pbx_sip::{Outbound, SipHandler, SipMessage};
use tokio::sync::broadcast;

fn loopback(port: u16) -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], port))
}

fn parse_outbound(out: &[Outbound]) -> Vec<(SocketAddr, SipMessage)> {
    out.iter()
        .filter_map(|item| {
            parse_message(&item.bytes)
                .ok()
                .map(|message| (item.addr, message))
        })
        .collect()
}

fn make_invite(caller: SocketAddr, call_id: &str) -> Vec<u8> {
    format!(
        "INVITE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-restart\r\n\
         To: <sip:bob@localhost>\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 1 INVITE\r\n\
         Max-Forwards: 70\r\n\
         Contact: <sip:alice@{caller}>\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
    .into_bytes()
}

fn answer_from_request(request: &SipMessage, to_tag: &str) -> Vec<u8> {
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
        "SIP/2.0 200 OK\r\nVia: {via}\r\nFrom: {from}\r\nTo: {to}\r\nCall-ID: {call_id}\r\nCSeq: {cseq}\r\nContact: <sip:bob@127.0.0.1:5800>\r\nContent-Length: 0\r\n\r\n"
    )
    .into_bytes()
}

fn make_bye(caller: SocketAddr, call_id: &str, to: &str) -> Vec<u8> {
    format!(
        "BYE sip:bob@localhost SIP/2.0\r\n\
         Via: SIP/2.0/UDP {caller};branch={branch}\r\n\
         From: <sip:alice@localhost>;tag=caller-restart\r\n\
         To: {to}\r\n\
         Call-ID: {call_id}\r\n\
         CSeq: 2 BYE\r\n\
         Max-Forwards: 70\r\n\
         Content-Length: 0\r\n\r\n",
        branch = new_branch()
    )
    .into_bytes()
}

async fn persist_events(
    store: &Store,
    events: &mut broadcast::Receiver<Event>,
) -> Result<(), String> {
    loop {
        match events.try_recv() {
            Ok(Event::DialogUpdated {
                call_id,
                local_tag,
                remote_tag,
                role,
                state,
                local_cseq,
                remote_cseq,
                target,
                remote_addr,
                peer_key,
                route_target,
                record_file,
            }) => {
                let record = DialogRecord {
                    call_id,
                    local_tag,
                    remote_tag,
                    role,
                    state,
                    local_cseq,
                    remote_cseq,
                    target,
                    remote_addr,
                    peer_key,
                    route_target,
                    record_file,
                    updated_at: SystemTime::now(),
                };
                store
                    .save_dialog(&record)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(Event::DialogRemoved { call_id, local_tag }) => {
                store
                    .delete_dialog(&call_id, &local_tag)
                    .await
                    .map_err(|error| error.to_string())?;
            }
            Ok(_) => {}
            Err(broadcast::error::TryRecvError::Empty)
            | Err(broadcast::error::TryRecvError::Closed) => break,
            Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restores_registrations_and_dialogs_after_restart_and_handles_bye() {
    let store = Store::connect("sqlite::memory:")
        .await
        .expect("memory store");
    store.migrate().await.expect("migrate");
    let callee = loopback(5800);
    let binding = ContactBinding {
        aor: "bob".to_string(),
        contact: "<sip:bob@127.0.0.1:5800>".to_string(),
        transport: Transport::Udp,
        source: callee,
        expires: 300,
        registered_at: SystemTime::now(),
    };
    store
        .save_registration(&binding)
        .await
        .expect("persist registration");

    let (registry, mut events) = Registry::new();
    registry.restore_registration(binding.clone());
    let handler = SipHandler::new(
        registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    );

    let caller = loopback(5700);
    let call_id = "call-restart";
    let out = parse_outbound(&handler.handle(&make_invite(caller, call_id), caller));
    let forwarded = out
        .iter()
        .find(|(addr, msg)| *addr == callee && msg.is_request())
        .map(|(_, msg)| msg.clone())
        .expect("INVITE forwarded to registered callee after restore");
    let ok = answer_from_request(&forwarded, "callee-restart");
    let out = parse_outbound(&handler.handle(&ok, callee));
    let ok_to_caller = out
        .iter()
        .find(|(addr, msg)| *addr == caller && msg.status_code() == Some(200))
        .map(|(_, msg)| msg.clone())
        .expect("200 OK forwarded to caller");
    let to_header = ok_to_caller.header("To").expect("To header").to_string();

    persist_events(&store, &mut events)
        .await
        .expect("persist dialog events");
    let dialogs = store.dialogs().await.expect("dialogs");
    assert_eq!(dialogs.len(), 2, "caller + callee dialog legs persisted");
    assert!(dialogs
        .iter()
        .any(|dialog| dialog.state == CallState::Established));
    drop(handler);

    // Simulate a restart: new registry and handler restored from storage.
    let (restored_registry, mut restored_events) = Registry::new();
    let registrations = store.load_registrations().await.expect("registrations");
    assert_eq!(registrations, vec![binding.clone()]);
    for registration in registrations {
        restored_registry.restore_registration(registration);
    }
    assert_eq!(
        restored_registry
            .lookup("bob")
            .expect("registrar contact restored")
            .source,
        callee
    );
    let restored_dialogs = store.dialogs().await.expect("restored dialogs");
    let restored_handler = SipHandler::new(
        restored_registry,
        loopback(5060),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
    )
    .with_restored_dialogs(restored_dialogs);

    let bye = make_bye(caller, call_id, &to_header);
    let out = parse_outbound(&restored_handler.handle(&bye, caller));
    assert!(out
        .iter()
        .any(|(addr, msg)| *addr == caller && msg.status_code() == Some(200)));
    assert!(
        out.iter()
            .any(|(addr, msg)| *addr == callee
                && msg.method() == Some(&pbx_sip::message::Method::Bye))
    );
    persist_events(&store, &mut restored_events)
        .await
        .expect("persist dialog removal");
    assert!(
        store.dialogs().await.expect("dialogs removed").is_empty(),
        "BYE after restart removes persisted dialogs"
    );
}
