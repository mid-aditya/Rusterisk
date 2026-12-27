//! Writes endpoint call lifecycle events into the configured SQLite/PostgreSQL store.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use pbx_acd::store::call_uuid;
use pbx_acd::{
    CallDirection, Cdr, CdrEventType, CelEvent, CelEventType, ChannelState, ClusterLocation,
    DialogRecord, DisconnectCause, RecordingRecord, Store, TranscriptRecord,
};
use pbx_core::accounts::EndpointStore;
use pbx_core::events::Event;
use pbx_core::model::CallState;
use pbx_core::registry::Registry;
use pbx_core::Aor;
use tokio::sync::broadcast;
use tracing::{debug, warn};
use uuid::Uuid;

#[derive(Clone)]
struct CallTrace {
    from: String,
    to: String,
    started: SystemTime,
    answered: Option<SystemTime>,
}

pub struct StorageWriter {
    store: Arc<Store>,
    calls: HashMap<String, CallTrace>,
    node_id: Option<String>,
    cdr_writer: Option<Arc<AtomicBool>>,
}

impl StorageWriter {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            calls: HashMap::new(),
            node_id: None,
            cdr_writer: None,
        }
    }

    pub fn with_cluster_node(mut self, node_id: String) -> Self {
        self.node_id = Some(node_id);
        self
    }

    pub fn with_cdr_writer(mut self, flag: Arc<AtomicBool>) -> Self {
        self.cdr_writer = Some(flag);
        self
    }

    fn can_write_cdr(&self) -> bool {
        self.cdr_writer
            .as_ref()
            .map_or(true, |flag| flag.load(Ordering::Relaxed))
    }

    pub async fn handle_event(&mut self, event: Event) {
        if let Err(error) = self.persist(event).await {
            warn!(%error, "failed to persist call event");
        }
    }

    async fn persist(&mut self, event: Event) -> Result<(), pbx_acd::StoreError> {
        match event {
            Event::EndpointRegistered(binding) => {
                self.store.save_registration(&binding).await?;
                if let Some(node_id) = &self.node_id {
                    self.store
                        .set_cluster_location(&ClusterLocation {
                            kind: "endpoint".to_string(),
                            key: binding.aor.clone(),
                            node_id: node_id.clone(),
                            detail: binding.contact.clone(),
                            updated_at: SystemTime::now(),
                        })
                        .await?;
                }
                debug!(aor = %binding.aor, contact = %binding.contact, "persisted registration");
            }
            Event::EndpointContactRemoved { aor, contact } => {
                self.store.delete_registration(&aor, &contact).await?;
                if let Some(node_id) = &self.node_id {
                    let remaining = self
                        .store
                        .load_registrations()
                        .await?
                        .into_iter()
                        .find(|binding| binding.aor == aor);
                    if let Some(binding) = remaining {
                        self.store
                            .set_cluster_location(&ClusterLocation {
                                kind: "endpoint".to_string(),
                                key: aor.clone(),
                                node_id: node_id.clone(),
                                detail: binding.contact,
                                updated_at: SystemTime::now(),
                            })
                            .await?;
                    } else {
                        self.store
                            .delete_cluster_location_for_node("endpoint", &aor, node_id)
                            .await?;
                    }
                }
                debug!(aor = %aor, contact = %contact, "removed persisted registration");
            }
            Event::EndpointUnregistered { aor } => {
                self.store.delete_registrations_for_aor(&aor).await?;
                if let Some(node_id) = &self.node_id {
                    self.store
                        .delete_cluster_location_for_node("endpoint", &aor, node_id)
                        .await?;
                }
                debug!(aor = %aor, "removed persisted registrations for AOR");
            }
            Event::DialogUpdated {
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
            } => {
                let dialog = DialogRecord {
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
                self.store.save_dialog(&dialog).await?;
                if let Some(node_id) = &self.node_id {
                    self.store
                        .set_cluster_location(&ClusterLocation {
                            kind: "call".to_string(),
                            key: dialog.call_id.clone(),
                            node_id: node_id.clone(),
                            detail: dialog.local_tag.clone(),
                            updated_at: SystemTime::now(),
                        })
                        .await?;
                }
                debug!(call_id = %dialog.call_id, local_tag = %dialog.local_tag, "persisted dialog leg");
            }
            Event::DialogRemoved { call_id, local_tag } => {
                self.store.delete_dialog(&call_id, &local_tag).await?;
                if let Some(node_id) = &self.node_id {
                    if self.store.dialog_count_for_call(&call_id).await? == 0 {
                        self.store
                            .delete_cluster_location_for_node("call", &call_id, node_id)
                            .await?;
                    }
                }
                debug!(call_id = %call_id, local_tag = %local_tag, "removed persisted dialog leg");
            }
            Event::CallCreated(session) => {
                let now = SystemTime::now();
                let call_id = call_uuid(&session.call_id);
                self.calls.insert(
                    session.call_id.clone(),
                    CallTrace {
                        from: session.from.clone(),
                        to: session.to.clone(),
                        started: now,
                        answered: None,
                    },
                );
                let cdr = build_cdr(
                    call_id,
                    CdrEventType::Start,
                    now,
                    &session.call_id,
                    &session.from,
                    &session.to,
                    0,
                    0,
                    DisconnectCause::Unknown,
                );
                if self.can_write_cdr() {
                    self.store.save_cdr(&cdr).await?;
                } else {
                    debug!(call_ref = %session.call_id, "CDR writer lease held by another node; skipping start CDR");
                }
                let cel = build_cel(
                    call_id,
                    now,
                    CelEventType::ChannelCreate,
                    &session.from,
                    ChannelState::Down,
                    &session.call_id,
                );
                self.store.save_cel(&cel).await?;
                debug!(call_ref = %session.call_id, "persisted call start");
            }
            Event::CallStateChanged { call_id, state } => {
                let now = SystemTime::now();
                let call = call_uuid(&call_id);
                let trace = self.calls.get(&call_id).cloned();
                let from = trace
                    .as_ref()
                    .map(|item| item.from.clone())
                    .unwrap_or_default();
                let to = trace
                    .as_ref()
                    .map(|item| item.to.clone())
                    .unwrap_or_default();

                let (cel_type, channel_state) = match state {
                    CallState::Trying => (CelEventType::ChannelUpdate, ChannelState::Down),
                    CallState::Proceeding => (CelEventType::ChannelProgress, ChannelState::Dialing),
                    CallState::Ringing => (CelEventType::ChannelRing, ChannelState::Ringing),
                    CallState::Established => (CelEventType::ChannelAnswer, ChannelState::Up),
                    CallState::Terminated => (CelEventType::ChannelHangup, ChannelState::Down),
                };
                let cel = build_cel(call, now, cel_type, &from, channel_state, &call_id);
                self.store.save_cel(&cel).await?;

                match state {
                    CallState::Established => {
                        if let Some(entry) = self.calls.get_mut(&call_id) {
                            entry.answered = Some(now);
                        } else {
                            self.calls.insert(
                                call_id.clone(),
                                CallTrace {
                                    from: from.clone(),
                                    to: to.clone(),
                                    started: now,
                                    answered: Some(now),
                                },
                            );
                        }
                        let cdr = build_cdr(
                            call,
                            CdrEventType::Answer,
                            now,
                            &call_id,
                            &from,
                            &to,
                            0,
                            0,
                            DisconnectCause::NormalClearing,
                        );
                        if self.can_write_cdr() {
                            self.store.save_cdr(&cdr).await?;
                        } else {
                            debug!(call_ref = %call_id, "CDR writer lease held by another node; skipping answer CDR");
                        }
                    }
                    CallState::Terminated => {
                        let trace = self.calls.remove(&call_id);
                        let (started, answered) = match &trace {
                            Some(trace) => (Some(trace.started), trace.answered),
                            None => (None, None),
                        };
                        let duration_secs = started
                            .map(|started| {
                                now.duration_since(started)
                                    .map(|duration| duration.as_secs())
                                    .unwrap_or(0)
                            })
                            .unwrap_or(0);
                        let talk_secs = answered
                            .map(|answered| {
                                now.duration_since(answered)
                                    .map(|duration| duration.as_secs())
                                    .unwrap_or(0)
                            })
                            .unwrap_or(0);
                        let cdr = build_cdr(
                            call,
                            CdrEventType::End,
                            now,
                            &call_id,
                            &from,
                            &to,
                            duration_secs,
                            talk_secs,
                            DisconnectCause::NormalClearing,
                        );
                        if self.can_write_cdr() {
                            self.store.save_cdr(&cdr).await?;
                        } else {
                            debug!(call_ref = %call_id, "CDR writer lease held by another node; skipping end CDR");
                        }
                    }
                    _ => {}
                }
            }
            Event::DtmfReceived {
                call_id,
                digit,
                duration_ms,
                volume,
            } => {
                let now = SystemTime::now();
                let call = call_uuid(&call_id);
                let mut extra = HashMap::new();
                extra.insert("call_ref".to_string(), call_id.clone());
                extra.insert("digit".to_string(), digit.to_string());
                if let Some(duration_ms) = duration_ms {
                    extra.insert("duration_ms".to_string(), duration_ms.to_string());
                }
                if let Some(volume) = volume {
                    extra.insert("volume".to_string(), volume.to_string());
                }
                let cel = CelEvent {
                    id: Uuid::new_v4(),
                    call_id: call,
                    event_time: now,
                    event_type: CelEventType::DTMF,
                    channel: format!("SIP/{}", call_id),
                    channel_state: ChannelState::Up,
                    application: Some("DTMF".to_string()),
                    application_data: Some(digit.to_string()),
                    extra,
                };
                self.store.save_cel(&cel).await?;
            }
            Event::RecordingStarted {
                call_id,
                path,
                mode,
            } => {
                let recording = RecordingRecord {
                    id: Uuid::new_v4(),
                    call_id: call_uuid(&call_id),
                    path,
                    mode,
                    format: "wav".to_string(),
                    started_at: SystemTime::now(),
                    duration_secs: None,
                };
                self.store.save_recording(&recording).await?;
                debug!(call_ref = %call_id, "persisted recording metadata");
            }
            Event::AiTranscript {
                call_id,
                session_id,
                text,
                is_final,
                confidence,
            } => {
                let transcript = TranscriptRecord {
                    id: Uuid::new_v4(),
                    call_id: call_uuid(&call_id),
                    session_id: Some(session_id),
                    source: "live".to_string(),
                    source_path: None,
                    text,
                    is_final,
                    confidence,
                    created_at: SystemTime::now(),
                };
                self.store.save_transcript(&transcript).await?;
                debug!(call_ref = %call_id, "persisted live AI transcript");
            }
            other => {
                debug!(?other, "core event not persisted");
            }
        }
        Ok(())
    }
}

fn build_cdr(
    call_id: Uuid,
    event_type: CdrEventType,
    timestamp: SystemTime,
    call_ref: &str,
    from: &str,
    to: &str,
    duration_secs: u64,
    talk_secs: u64,
    cause: DisconnectCause,
) -> Cdr {
    let mut metadata = HashMap::new();
    metadata.insert("call_ref".to_string(), call_ref.to_string());
    Cdr {
        id: Uuid::new_v4(),
        call_id,
        linked_id: None,
        event_type,
        timestamp,
        from: from.to_string(),
        to: to.to_string(),
        from_name: None,
        to_name: None,
        direction: CallDirection::Inbound,
        queue_id: None,
        agent_id: None,
        duration_secs,
        billable_secs: talk_secs,
        hold_time_secs: 0,
        talk_time_secs: talk_secs,
        wrap_up_time_secs: 0,
        ring_time_secs: 0,
        wait_time_secs: 0,
        disconnection_cause: cause,
        recording_path: None,
        metadata,
    }
}

fn build_cel(
    call_id: Uuid,
    event_time: SystemTime,
    event_type: CelEventType,
    from: &str,
    channel_state: ChannelState,
    call_ref: &str,
) -> CelEvent {
    let mut extra = HashMap::new();
    extra.insert("call_ref".to_string(), call_ref.to_string());
    CelEvent {
        id: Uuid::new_v4(),
        call_id,
        event_time,
        event_type,
        channel: format!("SIP/{}", from),
        channel_state,
        application: None,
        application_data: None,
        extra,
    }
}

/// Load endpoint rows from storage into the runtime endpoint store. Existing
/// endpoint IDs are replaced and their AORs are registered if not already present.
pub async fn load_endpoints(
    store: &Store,
    accounts: &EndpointStore,
) -> Result<usize, pbx_acd::StoreError> {
    let endpoints = store.endpoints().await?;
    let loaded = endpoints.len();
    for endpoint in endpoints {
        let endpoint_id = endpoint.id.clone();
        let aors = endpoint.aors.clone();
        accounts.upsert_endpoint(endpoint)?;
        for aor_id in aors {
            if accounts.aor(&aor_id).is_none() {
                accounts.add_aor(Aor::new(aor_id, endpoint_id.clone()))?;
            }
        }
    }
    Ok(loaded)
}

pub async fn load_registrations(
    store: &Store,
    registry: &Registry,
) -> Result<usize, pbx_acd::StoreError> {
    let registrations = store.load_registrations().await?;
    let mut loaded = 0;
    for binding in registrations {
        if binding.is_expired() {
            store
                .delete_registration(&binding.aor, &binding.contact)
                .await?;
            continue;
        }
        registry.restore_registration(binding);
        loaded += 1;
    }
    Ok(loaded)
}

pub fn spawn_storage_pump(
    mut writer: StorageWriter,
    mut events: broadcast::Receiver<Event>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => writer.handle_event(event).await,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    warn!(skipped, "storage event subscriber lagged");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use pbx_core::model::CallSession;
    use pbx_core::registry::Registry;
    use pbx_core::{Endpoint, EndpointStore};

    async fn memory_store() -> Arc<Store> {
        let store = Store::connect("sqlite::memory:")
            .await
            .expect("sqlite memory connects");
        store.migrate().await.expect("schema migrates");
        Arc::new(store)
    }

    #[tokio::test]
    async fn persists_call_lifecycle_into_cdr_and_cel() {
        let store = memory_store().await;
        let mut writer = StorageWriter::new(store.clone());

        writer
            .handle_event(Event::CallCreated(CallSession::new(
                "call-persist-1".to_string(),
                "alice".to_string(),
                "bob".to_string(),
            )))
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-persist-1".to_string(),
                state: CallState::Trying,
            })
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-persist-1".to_string(),
                state: CallState::Established,
            })
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-persist-1".to_string(),
                state: CallState::Terminated,
            })
            .await;

        let cdrs = store
            .cdrs_for_call_ref("call-persist-1")
            .await
            .expect("cdrs");
        assert_eq!(cdrs.len(), 3, "start, answer and end CDR rows");
        assert_eq!(cdrs[0].event_type, CdrEventType::Start);
        assert_eq!(cdrs[1].event_type, CdrEventType::Answer);
        assert_eq!(cdrs[2].event_type, CdrEventType::End);
        for cdr in &cdrs {
            assert_eq!(cdr.from, "alice");
            assert_eq!(cdr.to, "bob");
            assert_eq!(
                cdr.metadata.get("call_ref").map(String::as_str),
                Some("call-persist-1")
            );
            assert_eq!(cdr.call_id, call_uuid("call-persist-1"));
        }
        assert_eq!(cdrs[2].disconnection_cause, DisconnectCause::NormalClearing);
        assert!(cdrs[2].duration_secs >= cdrs[2].talk_time_secs);

        let events = store
            .cel_for_call_ref("call-persist-1")
            .await
            .expect("cel events");
        let kinds: Vec<CelEventType> = events.iter().map(|event| event.event_type).collect();
        assert_eq!(
            kinds,
            vec![
                CelEventType::ChannelCreate,
                CelEventType::ChannelUpdate,
                CelEventType::ChannelAnswer,
                CelEventType::ChannelHangup,
            ]
        );
        assert_eq!(events[0].channel, "SIP/alice");
        assert_eq!(events[2].channel_state, ChannelState::Up);
        assert_eq!(events[3].channel_state, ChannelState::Down);
        assert!(
            events
                .iter()
                .all(|event| event.extra.get("call_ref").map(String::as_str)
                    == Some("call-persist-1"))
        );
    }

    #[tokio::test]
    async fn persists_dtmf_and_recording_metadata() {
        let store = memory_store().await;
        let mut writer = StorageWriter::new(store.clone());
        writer
            .handle_event(Event::CallCreated(CallSession::new(
                "call-persist-2".to_string(),
                "alice".to_string(),
                "bob".to_string(),
            )))
            .await;
        writer
            .handle_event(Event::DtmfReceived {
                call_id: "call-persist-2".to_string(),
                digit: '7',
                duration_ms: Some(160),
                volume: Some(8),
            })
            .await;
        writer
            .handle_event(Event::RecordingStarted {
                call_id: "call-persist-2".to_string(),
                path: "recordings/call-persist-2.wav".to_string(),
                mode: "stereo".to_string(),
            })
            .await;

        let events = store
            .cel_for_call_ref("call-persist-2")
            .await
            .expect("cel events");
        let dtmf = events
            .iter()
            .find(|event| event.event_type == CelEventType::DTMF)
            .expect("DTMF CEL row");
        assert_eq!(dtmf.channel_state, ChannelState::Up);
        assert_eq!(dtmf.application.as_deref(), Some("DTMF"));
        assert_eq!(dtmf.application_data.as_deref(), Some("7"));
        assert_eq!(
            dtmf.extra.get("duration_ms").map(String::as_str),
            Some("160")
        );
        assert_eq!(dtmf.extra.get("volume").map(String::as_str), Some("8"));

        let recordings = store
            .recordings_for_call_ref("call-persist-2")
            .await
            .expect("recordings");
        assert_eq!(recordings.len(), 1);
        assert_eq!(recordings[0].path, "recordings/call-persist-2.wav");
        assert_eq!(recordings[0].mode, "stereo");
        assert_eq!(recordings[0].format, "wav");
        assert_eq!(recordings[0].duration_secs, None);
        assert_eq!(recordings[0].call_id, call_uuid("call-persist-2"));
    }

    #[tokio::test]
    async fn persists_live_ai_transcripts() {
        let store = memory_store().await;
        let mut writer = StorageWriter::new(store.clone());
        writer
            .handle_event(Event::AiTranscript {
                call_id: "call-ai-store".to_string(),
                session_id: "session-1".to_string(),
                text: "hello world".to_string(),
                is_final: true,
                confidence: 0.9,
            })
            .await;
        writer
            .handle_event(Event::AiTranscript {
                call_id: "call-ai-store".to_string(),
                session_id: "session-1".to_string(),
                text: "hel".to_string(),
                is_final: false,
                confidence: 0.4,
            })
            .await;

        let rows = store
            .transcripts_for_call_ref("call-ai-store")
            .await
            .expect("transcripts");
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.source == "live"));
        assert!(rows
            .iter()
            .all(|row| row.session_id.as_deref() == Some("session-1")));
        assert!(rows
            .iter()
            .any(|row| row.text == "hello world" && row.is_final));
        assert!(rows.iter().any(|row| row.text == "hel" && !row.is_final));
    }

    #[tokio::test]
    async fn persists_registrations_and_dialogs_and_restores_contacts() {
        use pbx_core::events::Event;
        use pbx_core::model::{CallState, ContactBinding, DialogRole, Transport};

        let store = memory_store().await;
        let mut writer = StorageWriter::new(store.clone());
        let binding = ContactBinding {
            aor: "bob".to_string(),
            contact: "<sip:bob@127.0.0.1:6000>".to_string(),
            transport: Transport::Udp,
            source: "127.0.0.1:6000".parse().expect("source"),
            expires: 300,
            registered_at: SystemTime::now(),
        };
        writer
            .handle_event(Event::EndpointRegistered(binding.clone()))
            .await;
        assert_eq!(
            store.load_registrations().await.expect("registrations"),
            vec![binding.clone()]
        );
        writer
            .handle_event(Event::EndpointContactRemoved {
                aor: "bob".to_string(),
                contact: binding.contact.clone(),
            })
            .await;
        assert!(store
            .load_registrations()
            .await
            .expect("registrations removed")
            .is_empty());
        writer
            .handle_event(Event::EndpointRegistered(binding.clone()))
            .await;
        writer
            .handle_event(Event::EndpointUnregistered {
                aor: "bob".to_string(),
            })
            .await;
        assert!(store
            .load_registrations()
            .await
            .expect("registrations removed for aor")
            .is_empty());

        writer
            .handle_event(Event::DialogUpdated {
                call_id: "call-persist-dialog".to_string(),
                local_tag: "local-1".to_string(),
                remote_tag: Some("remote-1".to_string()),
                role: DialogRole::Uas,
                state: CallState::Established,
                local_cseq: 1,
                remote_cseq: Some(2),
                target: Some("sip:bob@127.0.0.1:6000".to_string()),
                remote_addr: "127.0.0.1:6000".to_string(),
                peer_key: "call-persist-dialog;local-2".to_string(),
                route_target: Some("bob".to_string()),
                record_file: None,
            })
            .await;
        let dialogs = store.dialogs().await.expect("dialogs");
        assert_eq!(dialogs.len(), 1);
        assert_eq!(dialogs[0].call_id, "call-persist-dialog");
        assert_eq!(dialogs[0].state, CallState::Established);
        assert_eq!(dialogs[0].role, DialogRole::Uas);
        writer
            .handle_event(Event::DialogRemoved {
                call_id: "call-persist-dialog".to_string(),
                local_tag: "local-1".to_string(),
            })
            .await;
        assert!(store.dialogs().await.expect("dialogs removed").is_empty());

        let active = ContactBinding {
            aor: "bob".to_string(),
            contact: "<sip:bob@127.0.0.1:6000>".to_string(),
            transport: Transport::Udp,
            source: "127.0.0.1:6000".parse().expect("source"),
            expires: 300,
            registered_at: SystemTime::now(),
        };
        let expired = ContactBinding {
            aor: "bob".to_string(),
            contact: "<sip:bob@127.0.0.1:6001>".to_string(),
            source: "127.0.0.1:6001".parse().expect("expired source"),
            expires: 1,
            registered_at: SystemTime::now() - std::time::Duration::from_secs(10),
            ..active.clone()
        };
        store.save_registration(&active).await.expect("save active");
        store
            .save_registration(&expired)
            .await
            .expect("save expired");
        let registry = Registry::new().0;
        let loaded = load_registrations(&store, &registry)
            .await
            .expect("load registrations");
        assert_eq!(loaded, 1);
        assert_eq!(
            registry.lookup("bob").expect("active contact").source,
            active.source
        );
        assert_eq!(
            store.load_registrations().await.expect("only active").len(),
            1
        );
    }

    #[tokio::test]
    async fn cluster_locator_updates_and_cdr_writer_gate() {
        use pbx_core::events::Event;
        use pbx_core::model::{CallState, ContactBinding, DialogRole, Transport};
        use std::sync::atomic::AtomicBool;

        let store = memory_store().await;
        let writer_flag = Arc::new(AtomicBool::new(false));
        let mut writer = StorageWriter::new(store.clone())
            .with_cluster_node("node-a".to_string())
            .with_cdr_writer(writer_flag.clone());

        let binding = ContactBinding {
            aor: "bob".to_string(),
            contact: "<sip:bob@127.0.0.1:6000>".to_string(),
            transport: Transport::Udp,
            source: "127.0.0.1:6000".parse().expect("source"),
            expires: 300,
            registered_at: SystemTime::now(),
        };
        writer
            .handle_event(Event::EndpointRegistered(binding.clone()))
            .await;
        let endpoint_location = store
            .cluster_location("endpoint", "bob")
            .await
            .expect("endpoint location")
            .expect("location exists");
        assert_eq!(endpoint_location.node_id, "node-a");
        assert_eq!(endpoint_location.detail, binding.contact);

        writer
            .handle_event(Event::DialogUpdated {
                call_id: "call-cluster-locator".to_string(),
                local_tag: "local-1".to_string(),
                remote_tag: None,
                role: DialogRole::Uas,
                state: CallState::Established,
                local_cseq: 1,
                remote_cseq: Some(2),
                target: None,
                remote_addr: "127.0.0.1:5700".to_string(),
                peer_key: String::new(),
                route_target: None,
                record_file: None,
            })
            .await;
        let call_location = store
            .cluster_location("call", "call-cluster-locator")
            .await
            .expect("call location")
            .expect("call location exists");
        assert_eq!(call_location.node_id, "node-a");
        assert_eq!(call_location.detail, "local-1");
        writer
            .handle_event(Event::DialogRemoved {
                call_id: "call-cluster-locator".to_string(),
                local_tag: "local-1".to_string(),
            })
            .await;
        assert!(store
            .cluster_location("call", "call-cluster-locator")
            .await
            .expect("call location removed")
            .is_none());

        // Follower (no CDR lease) writes CEL but skips CDR rows.
        writer
            .handle_event(Event::CallCreated(CallSession::new(
                "call-follower".to_string(),
                "alice".to_string(),
                "bob".to_string(),
            )))
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-follower".to_string(),
                state: CallState::Established,
            })
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-follower".to_string(),
                state: CallState::Terminated,
            })
            .await;
        assert!(
            store
                .cdrs_for_call_ref("call-follower")
                .await
                .expect("cdrs")
                .is_empty(),
            "follower does not write CDR rows without the lease"
        );
        assert!(
            store
                .cel_for_call_ref("call-follower")
                .await
                .expect("cel")
                .len()
                >= 3
        );

        writer_flag.store(true, Ordering::Relaxed);
        writer
            .handle_event(Event::CallCreated(CallSession::new(
                "call-leader".to_string(),
                "alice".to_string(),
                "bob".to_string(),
            )))
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-leader".to_string(),
                state: CallState::Established,
            })
            .await;
        writer
            .handle_event(Event::CallStateChanged {
                call_id: "call-leader".to_string(),
                state: CallState::Terminated,
            })
            .await;
        assert_eq!(
            store
                .cdrs_for_call_ref("call-leader")
                .await
                .expect("leader cdrs")
                .len(),
            3,
            "lease holder writes start/answer/end CDRs"
        );
    }

    #[tokio::test]
    async fn storage_pump_writes_events_from_registry_bus() {
        let store = memory_store().await;
        let writer = StorageWriter::new(store.clone());
        let (registry, events) = Registry::new();
        let pump = spawn_storage_pump(writer, events);

        registry.create_call(CallSession::new(
            "call-pump-1".to_string(),
            "alice".to_string(),
            "bob".to_string(),
        ));
        registry.set_call_state("call-pump-1".to_string(), CallState::Established);
        registry.set_call_state("call-pump-1".to_string(), CallState::Terminated);

        let mut cdrs = Vec::new();
        for _ in 0..100 {
            cdrs = store.cdrs_for_call_ref("call-pump-1").await.expect("cdrs");
            if cdrs.len() >= 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(cdrs.len(), 3, "event bus pump persisted lifecycle CDRs");
        let cel = store.cel_for_call_ref("call-pump-1").await.expect("cel");
        assert!(cel.len() >= 3);
        pump.abort();
    }

    #[tokio::test]
    async fn load_endpoints_registers_db_endpoints_and_aors() {
        let store = memory_store().await;
        let mut stored = Endpoint::new("ep-db");
        stored.aors = vec!["1001".to_string()];
        stored.context = Some("internal".to_string());
        stored.codecs = vec!["opus".to_string()];
        store
            .upsert_endpoint(&stored)
            .await
            .expect("insert endpoint");

        let accounts = EndpointStore::new();
        let mut configured = Endpoint::new("ep-db");
        configured.context = Some("stale".to_string());
        accounts
            .add_endpoint(configured)
            .expect("configured endpoint");

        let loaded = load_endpoints(&store, &accounts)
            .await
            .expect("load endpoints");
        assert_eq!(loaded, 1);
        let runtime = accounts.endpoint("ep-db").expect("endpoint present");
        assert_eq!(
            runtime.context.as_deref(),
            Some("internal"),
            "storage endpoint overrides config"
        );
        assert_eq!(runtime.codecs, vec!["opus"]);
        let by_aor = accounts
            .endpoint_for_aor("1001")
            .expect("AOR maps to endpoint");
        assert_eq!(by_aor.id, "ep-db");
    }
}
