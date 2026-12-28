//! Voicemail Pro signaling: dialplan route, greeting/recording session,
//! DTMF controls and RFC 3842 MWI SUBSCRIBE/NOTIFY (message-summary).

use super::*;
use pbx_core::model::{Subscription, SubscriptionState};
use pbx_voicemail::store::validate_mailbox_id;
use pbx_voicemail::{is_message_summary_event, message_summary_body, MwiSummary, VoicemailStore};

const VOICEMAIL_SAMPLE_RATE: u32 = 8_000;

pub(super) enum VoicemailRecordingState {
    Pending,
    Recording,
    Saved,
    Discarded,
}

pub(super) struct VoicemailSession {
    mailbox: String,
    caller: String,
    caller_name: Option<String>,
    store: Arc<VoicemailStore>,
    samples: Arc<Mutex<Vec<i16>>>,
    task: Option<tokio::task::JoinHandle<()>>,
    relay: Option<Arc<RtpRelay>>,
    payload: Option<PayloadCodec>,
    state: VoicemailRecordingState,
    max_samples: usize,
}

#[derive(Clone)]
pub(super) struct MwiSubscription {
    mailbox: String,
    call_id: String,
    local_tag: String,
    remote_from: String,
    target_uri: String,
    peer: SocketAddr,
    expires: u32,
    subscribed_at: Instant,
}

impl SipHandler {
    /// Enable Voicemail Pro for `Voicemail(mailbox)` dialplan routes and MWI.
    pub fn with_voicemail(mut self, store: Arc<VoicemailStore>) -> Self {
        self.voicemail = Some(store);
        self
    }

    /// Maximum recorded voicemail length in seconds (default 180).
    pub fn with_voicemail_max_message_secs(mut self, secs: u64) -> Self {
        self.voicemail_max_secs = secs.max(1);
        self
    }

    pub(super) fn route_voicemail_invite(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        target: &str,
        mailbox: &str,
    ) -> Vec<Outbound> {
        let Some(store) = self.voicemail.clone() else {
            return self.reject(msg, peer, 503, "Service Unavailable");
        };
        if let Err(error) = validate_mailbox_id(mailbox) {
            debug!(%call_id, %error, "invalid voicemail mailbox in dialplan");
            return self.reject(msg, peer, 400, "Bad Request");
        }
        if let Err(error) = store.ensure_mailbox(mailbox, None) {
            warn!(%call_id, %error, "failed to prepare voicemail mailbox");
            return self.reject(msg, peer, 500, "Server Internal Error");
        }
        let out =
            self.handle_local_invite(msg, peer, call_id, target, Vec::new(), None, None, None);
        let accepted = out
            .first()
            .and_then(|item| parse_message(&item.bytes).ok())
            .and_then(|parsed| parsed.status_code())
            == Some(100);
        if accepted {
            let caller = msg.header("From").and_then(uri_user).unwrap_or_default();
            let caller = if caller.trim().is_empty() {
                "unknown".to_string()
            } else {
                caller
            };
            let caller_name = Some(caller_display_name(msg))
                .filter(|name| !name.trim().is_empty())
                .map(|name| name.trim().to_string());
            let max_samples = (self.voicemail_max_secs.max(1) as usize)
                .saturating_mul(VOICEMAIL_SAMPLE_RATE as usize);
            self.voicemail_sessions.insert(
                call_id.to_string(),
                VoicemailSession {
                    mailbox: mailbox.to_string(),
                    caller,
                    caller_name,
                    store,
                    samples: Arc::new(Mutex::new(Vec::new())),
                    task: None,
                    relay: None,
                    payload: None,
                    state: VoicemailRecordingState::Pending,
                    max_samples,
                },
            );
            debug!(%call_id, mailbox, "voicemail call awaiting SDP offer");
        }
        out
    }

    /// Start greeting/beep playback and caller recording once the local
    /// voicemail call is answered with SDP.
    pub(super) fn begin_voicemail_answer(
        &self,
        call_id: &str,
        relay: &Arc<RtpRelay>,
        payload: Option<PayloadCodec>,
        playback_handles: &Arc<Mutex<Vec<PlaybackHandle>>>,
    ) {
        let Some(mut session) = self.voicemail_sessions.get_mut(call_id) else {
            return;
        };
        if !matches!(session.state, VoicemailRecordingState::Pending) {
            return;
        }
        let Some(payload) = payload else {
            warn!(%call_id, "voicemail call has no negotiated audio codec");
            session.state = VoicemailRecordingState::Discarded;
            return;
        };
        session.relay = Some(relay.clone());
        session.payload = Some(payload);

        let mut clips = Vec::new();
        match session.store.greeting_wav(&session.mailbox) {
            Ok(Some(wav)) => match AudioClip::from_wav(&wav) {
                Ok(clip) if !clip.is_empty() => clips.push(clip),
                Ok(_) => {}
                Err(error) => {
                    warn!(%call_id, %error, "failed to decode voicemail greeting");
                }
            },
            Ok(None) => {}
            Err(error) => {
                warn!(%call_id, %error, "failed to read voicemail greeting");
            }
        }
        clips.push(Self::voicemail_beep_clip());
        if let Ok(mut handles) = playback_handles.lock() {
            if let Some(handle) =
                relay.play_at(0, true, Playlist::new(clips, false).play(), payload)
            {
                handles.push(handle);
            }
        }

        session.samples = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut pcm_rx) = relay.tap_at(0, Direction::Caller, payload) {
            let samples = session.samples.clone();
            let max_samples = session.max_samples;
            let task = tokio::spawn(async move {
                while let Some(pcm) = pcm_rx.recv().await {
                    if pcm.is_empty() {
                        continue;
                    }
                    if let Ok(mut buffer) = samples.lock() {
                        let remaining = max_samples.saturating_sub(buffer.len());
                        if remaining > 0 {
                            let take = remaining.min(pcm.len());
                            buffer.extend_from_slice(&pcm[..take]);
                        }
                    }
                }
            });
            session.task = Some(task);
            session.state = VoicemailRecordingState::Recording;
            debug!(
                call_id = %call_id,
                mailbox = %session.mailbox,
                "voicemail greeting played and caller recording started"
            );
        } else {
            warn!(call_id = %call_id, "failed to tap caller audio for voicemail");
            session.state = VoicemailRecordingState::Discarded;
        }
    }

    fn save_voicemail_session(&self, call_id: &str) -> Option<Uuid> {
        let mut session = self.voicemail_sessions.get_mut(call_id)?;
        if !matches!(session.state, VoicemailRecordingState::Recording) {
            return None;
        }
        if let Some(task) = session.task.take() {
            task.abort();
        }
        if let Some(relay) = &session.relay {
            relay.clear_tap_at(0, Direction::Caller);
        }
        let samples = session
            .samples
            .lock()
            .map(|buffer| buffer.clone())
            .unwrap_or_default();
        if samples.is_empty() {
            session.state = VoicemailRecordingState::Discarded;
            debug!(call_id = %call_id, mailbox = %session.mailbox, "voicemail discarded (empty)");
            return None;
        }
        match session.store.save_message_from_samples(
            &session.mailbox,
            &session.caller,
            session.caller_name.as_deref(),
            &samples,
        ) {
            Ok(message) => {
                session.state = VoicemailRecordingState::Saved;
                debug!(
                    call_id = %call_id,
                    mailbox = %session.mailbox,
                    message_id = %message.id,
                    duration_ms = message.duration_ms,
                    "voicemail saved"
                );
                Some(message.id)
            }
            Err(error) => {
                session.state = VoicemailRecordingState::Discarded;
                warn!(call_id = %call_id, %error, "failed to save voicemail");
                None
            }
        }
    }

    /// DTMF menu/stop via SIP INFO while leaving a voicemail:
    /// `1`/`#` save and stop, `2` discard and re-record, `3`/`*` discard.
    pub(super) fn handle_voicemail_info(
        &self,
        leg: &CallLeg,
        call_id: &str,
        msg: &SipMessage,
        peer: SocketAddr,
    ) -> Vec<Outbound> {
        let Some(info) =
            crate::dtmf::parse_info_dtmf(msg.header("Content-Type").unwrap_or(""), &msg.body)
        else {
            return self.reject(msg, peer, 415, "Unsupported Media Type");
        };
        match info.digit.as_char() {
            '1' | '#' => {
                self.save_voicemail_session(call_id);
            }
            '2' => {
                if let Some(session) = self.voicemail_sessions.get_mut(call_id) {
                    if matches!(session.state, VoicemailRecordingState::Recording) {
                        if let Ok(mut samples) = session.samples.lock() {
                            samples.clear();
                        }
                        if let (Some(relay), Some(payload)) =
                            (session.relay.clone(), session.payload)
                        {
                            let clip = Self::voicemail_beep_clip();
                            if let Some(handle) = relay.play_at(
                                0,
                                true,
                                Playlist::from_clip(clip, false).play(),
                                payload,
                            ) {
                                if let Ok(mut handles) = leg.playback_handles.lock() {
                                    handles.push(handle);
                                }
                            }
                        }
                        debug!(call_id = %call_id, "voicemail re-record requested by DTMF 2");
                    }
                }
            }
            '3' | '*' => {
                if let Some(mut session) = self.voicemail_sessions.get_mut(call_id) {
                    if matches!(session.state, VoicemailRecordingState::Recording) {
                        if let Some(task) = session.task.take() {
                            task.abort();
                        }
                        if let Some(relay) = &session.relay {
                            relay.clear_tap_at(0, Direction::Caller);
                        }
                        if let Ok(mut samples) = session.samples.lock() {
                            samples.clear();
                        }
                        session.state = VoicemailRecordingState::Discarded;
                        debug!(call_id = %call_id, "voicemail discarded by DTMF");
                    }
                }
            }
            _ => {}
        }
        vec![Outbound {
            bytes: dialog_response(msg, 200, "OK", &leg.dialog.local_tag).into_bytes(),
            addr: peer,
        }]
    }

    /// Finalize/cleanup the voicemail session when the call ends (BYE/CANCEL).
    pub(super) fn finish_voicemail_call(&self, call_id: &str) {
        let Some((_, mut session)) = self.voicemail_sessions.remove(call_id) else {
            return;
        };
        if let Some(task) = session.task.take() {
            task.abort();
        }
        if let Some(relay) = &session.relay {
            relay.clear_tap_at(0, Direction::Caller);
        }
        if !matches!(session.state, VoicemailRecordingState::Recording) {
            return;
        }
        let samples = session
            .samples
            .lock()
            .map(|buffer| buffer.clone())
            .unwrap_or_default();
        if samples.is_empty() {
            return;
        }
        match session.store.save_message_from_samples(
            &session.mailbox,
            &session.caller,
            session.caller_name.as_deref(),
            &samples,
        ) {
            Ok(message) => {
                debug!(
                    call_id = %call_id,
                    mailbox = %session.mailbox,
                    message_id = %message.id,
                    "voicemail finalized on hangup"
                );
            }
            Err(error) => {
                warn!(call_id = %call_id, %error, "failed to finalize voicemail on hangup");
            }
        }
    }

    fn voicemail_beep_clip() -> AudioClip {
        let samples: Vec<i16> = (0..(VOICEMAIL_SAMPLE_RATE / 5))
            .map(|index| {
                let t = index as f32 / VOICEMAIL_SAMPLE_RATE as f32;
                ((2.0 * std::f32::consts::PI * 1_000.0 * t).sin() * 6_000.0) as i16
            })
            .collect();
        AudioClip::from_pcm(samples, VOICEMAIL_SAMPLE_RATE)
    }

    pub(super) fn handle_subscribe(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
        let Some(call_id) = msg.header("Call-ID").map(str::to_string) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(from_header) = msg.header("From").map(str::to_string) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(to_header) = msg.header("To").map(str::to_string) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(from_tag) = extract_tag(&from_header) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let event = msg.header("Event").unwrap_or("");
        if !is_message_summary_event(event) {
            return self.reject(msg, peer, 489, "Bad Event");
        }
        let expires = msg
            .header("Expires")
            .and_then(|value| value.trim().parse::<u32>().ok())
            .unwrap_or(300);
        let mailbox = uri_user(&to_header)
            .or_else(|| msg.request_uri().and_then(uri_user))
            .unwrap_or_default();
        let key = format!("{call_id};{from_tag}");

        if expires == 0 {
            let existing = self.mwi_subscriptions.remove(&key).map(|(_, sub)| sub);
            let local_tag = existing
                .as_ref()
                .map(|sub| sub.local_tag.clone())
                .unwrap_or_else(new_local_tag);
            let mut out = Vec::new();
            if let Some(sub) = &existing {
                self.registry
                    .remove_subscription(&sub.call_id, &sub.local_tag);
                self.registry.send_event(Event::SubscriptionTerminated {
                    call_id: sub.call_id.clone(),
                    local_tag: sub.local_tag.clone(),
                });
                if let Some(store) = &self.voicemail {
                    if let Ok(summary) = store.mwi_summary(&sub.mailbox) {
                        out.push(self.build_mwi_notify(
                            sub,
                            &summary,
                            false,
                            Some("unsubscribe"),
                            0,
                        ));
                    }
                }
            }
            let resp = self.subscription_response(msg, &local_tag, 0);
            out.insert(
                0,
                Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                },
            );
            return out;
        }

        let Some(store) = self.voicemail.clone() else {
            return self.reject(msg, peer, 503, "Service Unavailable");
        };
        match store.mailbox(&mailbox) {
            Ok(Some(_)) => {}
            Ok(None) => return self.reject(msg, peer, 404, "Not Found"),
            Err(_) => return self.reject(msg, peer, 400, "Bad Request"),
        }
        let local_tag = self
            .mwi_subscriptions
            .get(&key)
            .map(|entry| entry.local_tag.clone())
            .unwrap_or_else(new_local_tag);
        let contact = msg
            .header("Contact")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("<sip:{mailbox}@{peer}>"));
        let target_uri = contact_uri(&contact).unwrap_or_else(|| format!("sip:{mailbox}@{peer}"));
        let subscription = MwiSubscription {
            mailbox: mailbox.clone(),
            call_id: call_id.clone(),
            local_tag: local_tag.clone(),
            remote_from: from_header.clone(),
            target_uri,
            peer,
            expires,
            subscribed_at: Instant::now(),
        };
        let core_subscription = Subscription {
            call_id: call_id.clone(),
            local_tag: local_tag.clone(),
            remote_tag: from_tag.clone(),
            event: "message-summary".to_string(),
            state: SubscriptionState::Active,
            expires,
            remote_contact: contact,
        };
        self.registry.store_subscription(core_subscription.clone());
        self.registry
            .send_event(Event::SubscriptionCreated(core_subscription));
        self.mwi_subscriptions.insert(key, subscription.clone());
        let mut out = vec![Outbound {
            bytes: self
                .subscription_response(msg, &local_tag, expires)
                .into_bytes(),
            addr: peer,
        }];
        if let Ok(summary) = store.mwi_summary(&mailbox) {
            out.push(self.build_mwi_notify(&subscription, &summary, true, None, expires));
        }
        debug!(%call_id, mailbox = %mailbox, expires, "MWI message-summary subscription accepted");
        out
    }

    /// Look up an active MWI subscription stored in the core registry.
    pub fn mwi_subscription(&self, call_id: &str, local_tag: &str) -> Option<Subscription> {
        self.registry.get_subscription(call_id, local_tag)
    }

    /// Send a `message-summary` NOTIFY to every active subscriber of `mailbox`.
    pub fn notify_mwi(&self, mailbox: &str) -> Vec<Outbound> {
        let Some(store) = &self.voicemail else {
            return Vec::new();
        };
        let Ok(summary) = store.mwi_summary(mailbox) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut expired = Vec::new();
        for entry in self.mwi_subscriptions.iter() {
            if entry.mailbox != mailbox {
                continue;
            }
            let elapsed = entry.subscribed_at.elapsed().as_secs().min(u32::MAX as u64) as u32;
            let remaining = entry.expires.saturating_sub(elapsed);
            if remaining == 0 {
                expired.push(entry.key().clone());
                out.push(self.build_mwi_notify(entry.value(), &summary, false, Some("timeout"), 0));
            } else {
                out.push(self.build_mwi_notify(entry.value(), &summary, true, None, remaining));
            }
        }
        for key in expired {
            if let Some((_, sub)) = self.mwi_subscriptions.remove(&key) {
                self.registry
                    .remove_subscription(&sub.call_id, &sub.local_tag);
                self.registry.send_event(Event::SubscriptionTerminated {
                    call_id: sub.call_id.clone(),
                    local_tag: sub.local_tag.clone(),
                });
            }
        }
        out
    }

    fn subscription_response(&self, msg: &SipMessage, local_tag: &str, expires: u32) -> SipMessage {
        let mut resp = dialog_response(msg, 200, "OK", local_tag);
        resp.set_header("Contact", &b2bua_contact(self.bind_addr));
        resp.set_header("Expires", &expires.to_string());
        resp.set_header("Event", "message-summary");
        resp.set_header("Allow-Events", "message-summary, refer");
        resp.set_header("Server", "Rusterisk/0.1");
        resp
    }

    fn build_mwi_notify(
        &self,
        sub: &MwiSubscription,
        summary: &MwiSummary,
        active: bool,
        reason: Option<&str>,
        remaining: u32,
    ) -> Outbound {
        let mut notify = SipMessage::new_request(Method::Notify, &sub.target_uri);
        notify.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        notify.set_header("Max-Forwards", "70");
        notify.set_header(
            "From",
            &format!("<sip:rusterisk@{}>;tag={}", self.bind_addr, sub.local_tag),
        );
        notify.set_header("To", &sub.remote_from);
        notify.set_header("Call-ID", &sub.call_id);
        let cseq = self
            .notify_cseq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        notify.set_header("CSeq", &format!("{cseq} NOTIFY"));
        notify.set_header("Contact", &b2bua_contact(self.bind_addr));
        notify.set_header("Event", "message-summary");
        let state = if active {
            format!("active;expires={remaining}")
        } else {
            format!("terminated;reason={}", reason.unwrap_or("timeout"))
        };
        notify.set_header("Subscription-State", &state);
        notify.set_header("Content-Type", "application/simple-message-summary");
        notify.body = message_summary_body(summary).into_bytes();
        Outbound {
            bytes: notify.into_bytes(),
            addr: sub.peer,
        }
    }
}

fn contact_uri(contact: &str) -> Option<String> {
    let trimmed = contact.trim();
    let uri = if let Some(start) = trimmed.find('<') {
        let rest = &trimmed[start + 1..];
        rest.find('>').map(|end| &rest[..end])?
    } else {
        trimmed.split(';').next().unwrap_or(trimmed)
    };
    let uri = uri.trim();
    if uri.is_empty() {
        None
    } else {
        Some(uri.to_string())
    }
}
