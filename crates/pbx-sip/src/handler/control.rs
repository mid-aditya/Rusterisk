//! Call control operations exposed over the WebSocket control plane.
//!
//! Operations act on the live B2BUA dialogs and their RTP relays. Originated
//! calls are single-leg UAC dialogs (the PBX owns the caller side) that can be
//! played to, recorded, put on hold or bridged with another call.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use pbx_core::events::Event;
use pbx_core::model::{CallSession, CallState, Dialog, DialogRole, UacEvent};
use pbx_media::codec::PayloadCodec;
use pbx_media::playback::{AudioClip, Playlist};
use pbx_media::recording::RecordingMode;
use pbx_media::sdp::SdpSession;
use pbx_media::RtpRelay;
use thiserror::Error;
use tracing::debug;

use crate::message::{new_branch, uri_user, Method, SipMessage};
use crate::negotiation;

use super::{
    b2bua_contact, dialog_key, empty_playback_handles, extract_tag, host_for_uri, new_local_tag,
    sip_uri_for_target, CallLeg, Outbound, SipHandler, TransferContext,
};

#[derive(Debug, Error)]
pub enum CallControlError {
    #[error("call not found: {0}")]
    CallNotFound(String),
    #[error("endpoint not registered: {0}")]
    EndpointNotFound(String),
    #[error("call has no media relay")]
    NoRelay,
    #[error("call has no SDP to renegotiate")]
    NoSdp,
    #[error("audio file not found: {0}")]
    FileNotFound(String),
    #[error("audio file invalid: {0}")]
    Audio(String),
    #[error("invalid leg: {0}")]
    InvalidLeg(String),
    #[error("invalid recording mode: {0}")]
    InvalidMode(String),
    #[error("call has no suitable codec")]
    NoCodec,
    #[error("cannot bridge a call with itself")]
    SameCall,
    #[error("relay bind failed: {0}")]
    RelayBind(String),
    #[error("no outbound transport available")]
    NoOutbound,
    #[error("server is draining for upgrade")]
    Draining,
    #[error("license restriction: {0}")]
    License(String),
}

fn transfer_offer_sdp(advertise_ip: IpAddr, media_port: u16) -> String {
    let host = host_for_uri(advertise_ip);
    let family = if advertise_ip.is_ipv4() { "IP4" } else { "IP6" };
    format!(
        "v=0\r\n\
         o=rusterisk 1 1 IN {family} {host}\r\n\
         s=-\r\n\
         c=IN {family} {host}\r\n\
         t=0 0\r\n\
         m=audio {media_port} RTP/AVP 0 8\r\n"
    )
}

impl TransferContext {
    fn emit_dialog(&self, key: &str) {
        let Some(leg) = self.dialogs.get(key).map(|leg| leg.clone()) else {
            return;
        };
        self.registry.send_event(Event::DialogUpdated {
            call_id: leg.dialog.call_id.clone(),
            local_tag: leg.dialog.local_tag.clone(),
            remote_tag: leg.dialog.remote_tag.clone(),
            role: leg.dialog.role,
            state: leg.dialog.state,
            local_cseq: leg.dialog.local_cseq,
            remote_cseq: leg.dialog.remote_cseq,
            target: leg.dialog.target.clone(),
            remote_addr: leg.remote_addr.to_string(),
            peer_key: leg.peer_key.clone(),
            route_target: leg.route_target.clone(),
            record_file: leg.record_file.clone(),
        });
    }

    pub(super) fn transfer_invite(
        &self,
        call_id: &str,
        caller_key: &str,
        target: &str,
    ) -> Result<(), CallControlError> {
        let outbound = self
            .outbound_tx
            .clone()
            .ok_or(CallControlError::NoOutbound)?;
        let caller = self
            .dialogs
            .get(caller_key)
            .map(|leg| leg.clone())
            .ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))?;
        let relay = caller.relay.clone().ok_or(CallControlError::NoRelay)?;
        let binding = self
            .registry
            .lookup(target)
            .map_err(|_| CallControlError::EndpointNotFound(target.to_string()))?;
        let media_addr = relay
            .callee_addr_at(0, self.advertise_ip)
            .map_err(|error| CallControlError::RelayBind(error.to_string()))?;
        let offer = transfer_offer_sdp(self.advertise_ip, media_addr.port());
        let local_tag = new_local_tag();
        let key = dialog_key(call_id, &local_tag);
        let request_uri = sip_uri_for_target(target, binding.source);
        let mut invite = SipMessage::new_request(Method::Invite, &request_uri);
        invite.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        invite.set_header("Max-Forwards", "70");
        invite.set_header(
            "From",
            &format!("<sip:ai@{}>;tag={local_tag}", self.bind_addr),
        );
        invite.set_header("To", &format!("<sip:{target}@{}>", self.bind_addr));
        invite.set_header("Call-ID", call_id);
        invite.set_header("CSeq", "1 INVITE");
        invite.set_header("Contact", &b2bua_contact(self.bind_addr));
        invite.set_header("Content-Type", "application/sdp");
        invite.body = offer.clone().into_bytes();
        invite.set_header("Content-Length", &invite.body.len().to_string());

        let mut dialog = Dialog::new_uac(call_id.to_string(), local_tag.clone(), 1);
        dialog.target = Some(request_uri);
        dialog.local_sdp = Some(offer);
        self.dialogs.insert(
            key.clone(),
            CallLeg {
                dialog,
                remote_addr: binding.source,
                relay: Some(relay),
                peer_key: caller_key.to_string(),
                invite_request: Some(invite.clone()),
                codecs: Vec::new(),
                route_target: None,
                local_playback: None,
                local_ivr: None,
                record_file: None,
                queue: None,
                local_ai: None,
                ai_session: None,
                transfer_pending: true,
                playback_handles: empty_playback_handles(),
            },
        );
        if let Some(mut caller_leg) = self.dialogs.get_mut(caller_key) {
            caller_leg.peer_key = key.clone();
            caller_leg.local_ai = None;
            caller_leg.ai_session = None;
        }
        self.emit_dialog(&key);
        self.emit_dialog(caller_key);
        let bytes = invite.into_bytes();
        outbound
            .send(Outbound {
                bytes,
                addr: binding.source,
            })
            .map_err(|_| CallControlError::NoOutbound)?;
        debug!(call_id, target, "AI transfer INVITE sent");
        Ok(())
    }
}

/// Outcome of originating a new outbound call leg.
#[derive(Debug, Clone)]
pub struct OriginateOutcome {
    pub call_id: String,
    pub outbound: Vec<Outbound>,
}

#[derive(Debug, Clone)]
pub(super) struct PendingControl {
    method: String,
    target_uri: String,
}

fn rewrite_sdp_direction(sdp: &str, direction: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut in_media = false;
    let mut saw_direction = false;
    for line in sdp.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("m=") {
            if in_media && !saw_direction {
                out.push(format!("a={direction}"));
            }
            in_media = true;
            saw_direction = false;
            out.push(trimmed.to_string());
            continue;
        }
        if in_media
            && (trimmed.starts_with("a=sendrecv")
                || trimmed.starts_with("a=sendonly")
                || trimmed.starts_with("a=recvonly")
                || trimmed.starts_with("a=inactive"))
        {
            out.push(format!("a={direction}"));
            saw_direction = true;
            continue;
        }
        out.push(trimmed.to_string());
    }
    if in_media && !saw_direction {
        out.push(format!("a={direction}"));
    }
    format!("{}\r\n", out.join("\r\n"))
}

fn response_contact_uri(msg: &SipMessage) -> Option<String> {
    let contact = msg.header("Contact")?.trim();
    let uri = if let Some(start) = contact.find('<') {
        let after = &contact[start + 1..];
        let end = after.find('>').unwrap_or(after.len());
        after[..end].trim().to_string()
    } else {
        contact
            .split(';')
            .next()
            .unwrap_or(contact)
            .trim()
            .to_string()
    };
    (!uri.is_empty()).then_some(uri)
}

impl SipHandler {
    fn call_relay(&self, call_id: &str) -> Option<Arc<RtpRelay>> {
        let prefix = format!("{call_id};");
        for entry in self.dialogs.iter() {
            if entry.key().starts_with(&prefix) && entry.value().relay.is_some() {
                return entry.value().relay.clone();
            }
        }
        None
    }

    fn select_leg_key(&self, call_id: &str, leg: Option<&str>) -> Result<String, CallControlError> {
        let requested = leg.unwrap_or("caller");
        if !matches!(requested, "caller" | "callee" | "any") {
            return Err(CallControlError::InvalidLeg(requested.to_string()));
        }
        let caller = self.find_caller_key(call_id);
        let callee = self.find_callee_keys(call_id).into_iter().next();
        let selected = match requested {
            "caller" => caller.or(callee),
            "callee" => callee.or(caller),
            _ => caller.or(callee),
        };
        selected.ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))
    }

    fn in_dialog_target(&self, leg: &CallLeg) -> String {
        if let Some(target) = &leg.dialog.target {
            if target.starts_with("sip:") || target.starts_with("sips:") {
                return target.clone();
            }
        }
        let user = leg
            .dialog
            .target
            .as_deref()
            .and_then(uri_user)
            .unwrap_or_else(|| "remote".to_string());
        sip_uri_for_target(&user, leg.remote_addr)
    }

    fn build_dialog_request(
        &self,
        leg: &CallLeg,
        method: Method,
        target_uri: &str,
        cseq: u32,
        body: Option<(&str, Vec<u8>)>,
        extra: &[(&str, &str)],
    ) -> SipMessage {
        let mut req = SipMessage::new_request(method.clone(), target_uri);
        req.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        req.set_header("Max-Forwards", "70");
        req.set_header(
            "From",
            &format!(
                "<sip:rusterisk@{}>;tag={}",
                self.bind_addr, leg.dialog.local_tag
            ),
        );
        let peer_user = uri_user(target_uri).unwrap_or_else(|| "remote".to_string());
        let to = match &leg.dialog.remote_tag {
            Some(tag) => format!("<sip:{peer_user}@{}>;tag={}", self.bind_addr, tag),
            None => format!("<sip:{peer_user}@{}>", self.bind_addr),
        };
        req.set_header("To", &to);
        req.set_header("Call-ID", &leg.dialog.call_id);
        req.set_header("CSeq", &format!("{cseq} {}", method.as_str()));
        req.set_header("Contact", &b2bua_contact(self.bind_addr));
        for (name, value) in extra {
            req.set_header(name, value);
        }
        if let Some((content_type, data)) = body {
            req.set_header("Content-Type", content_type);
            req.body = data;
        }
        req.set_header("Content-Length", &req.body.len().to_string());
        req
    }

    fn build_ack_from_response(&self, response: &SipMessage, target_uri: &str) -> SipMessage {
        let mut ack = SipMessage::new_request(Method::Ack, target_uri);
        ack.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        ack.set_header("Max-Forwards", "70");
        if let Some(from) = response.header("From") {
            ack.set_header("From", from);
        }
        if let Some(to) = response.header("To") {
            ack.set_header("To", to);
        }
        if let Some(call_id) = response.header("Call-ID") {
            ack.set_header("Call-ID", call_id);
        }
        let number = response
            .header("CSeq")
            .and_then(|cseq| cseq.split_whitespace().next())
            .unwrap_or("1");
        ack.set_header("CSeq", &format!("{number} ACK"));
        ack.set_header("Content-Length", "0");
        ack
    }

    fn leg_payload_codec(&self, leg: &CallLeg) -> Result<PayloadCodec, CallControlError> {
        let body = leg
            .dialog
            .remote_sdp
            .as_deref()
            .or(leg.dialog.local_sdp.as_deref())
            .ok_or(CallControlError::NoSdp)?;
        let session = SdpSession::parse(body.as_bytes()).ok_or(CallControlError::NoSdp)?;
        let media = session
            .media
            .iter()
            .find(|media| media.kind == "audio")
            .ok_or(CallControlError::NoCodec)?;
        negotiation::choose_codec(&media.codec_formats()).ok_or(CallControlError::NoCodec)
    }

    fn offline_offer_sdp(&self, media_port: u16) -> String {
        let host = host_for_uri(self.advertise_ip);
        let family = if self.advertise_ip.is_ipv4() {
            "IP4"
        } else {
            "IP6"
        };
        format!(
            "v=0\r\n\
             o=rusterisk 1 1 IN {family} {host}\r\n\
             s=-\r\n\
             c=IN {family} {host}\r\n\
             t=0 0\r\n\
             m=audio {media_port} RTP/AVP 0\r\n"
        )
    }

    /// Originate a new outbound call leg from `from` to a registered endpoint.
    pub async fn control_originate(
        &self,
        from: &str,
        to: &str,
    ) -> Result<OriginateOutcome, CallControlError> {
        if self.is_draining() {
            return Err(CallControlError::Draining);
        }
        if let Some(license) = &self.license {
            license
                .check_new_call(std::time::SystemTime::now(), self.active_calls())
                .map_err(|block| CallControlError::License(block.to_string()))?;
        }
        let target = self
            .registry
            .lookup(to)
            .map_err(|_| CallControlError::EndpointNotFound(to.to_string()))?;
        let relay = RtpRelay::bind_streams(self.media_bind_ip, 1)
            .await
            .map_err(|error| CallControlError::RelayBind(error.to_string()))?;
        let media_addr = relay
            .callee_addr_at(0, self.advertise_ip)
            .map_err(|error| CallControlError::RelayBind(error.to_string()))?;
        // No await between admission and insertion of the dialog.
        let admission = self.lock_admission();
        if let Some(license) = self.license.as_ref() {
            let active =
                self.admission_active_calls(admission.as_ref().map(|guard| guard.as_slice()));
            if let Err(block) = license.check_new_call(std::time::SystemTime::now(), active) {
                return Err(CallControlError::License(block.to_string()));
            }
        }
        let offer = self.offline_offer_sdp(media_addr.port());
        let call_id = format!("ctrl-{:x}", fastrand::u64(..));
        self.attach_relay_capture(&relay, &call_id);
        let local_tag = new_local_tag();
        let key = dialog_key(&call_id, &local_tag);
        let request_uri = sip_uri_for_target(to, target.source);
        let mut invite = SipMessage::new_request(Method::Invite, &request_uri);
        invite.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        invite.set_header("Max-Forwards", "70");
        invite.set_header(
            "From",
            &format!("<sip:{from}@{}>;tag={local_tag}", self.bind_addr),
        );
        invite.set_header("To", &format!("<sip:{to}@{}>", self.bind_addr));
        invite.set_header("Call-ID", &call_id);
        invite.set_header("CSeq", "1 INVITE");
        invite.set_header("Contact", &b2bua_contact(self.bind_addr));
        invite.set_header("Content-Type", "application/sdp");
        invite.body = offer.clone().into_bytes();
        invite.set_header("Content-Length", &invite.body.len().to_string());

        let mut dialog = Dialog::new_uac(call_id.clone(), local_tag.clone(), 1);
        dialog.target = Some(request_uri);
        dialog.local_sdp = Some(offer);
        self.insert_dialog(
            key,
            CallLeg {
                dialog,
                remote_addr: target.source,
                relay: Some(Arc::new(relay)),
                peer_key: String::new(),
                invite_request: Some(invite.clone()),
                codecs: Vec::new(),
                route_target: None,
                local_playback: None,
                local_ivr: None,
                record_file: None,
                queue: None,
                local_ai: None,
                ai_session: None,
                transfer_pending: false,
                playback_handles: empty_playback_handles(),
            },
        );
        self.registry.create_call(CallSession::new(
            call_id.clone(),
            from.to_string(),
            to.to_string(),
        ));
        self.registry
            .set_call_state(call_id.clone(), CallState::Trying);
        debug!(call_id = %call_id, from = %from, to = %to, "originated control call");
        Ok(OriginateOutcome {
            call_id,
            outbound: vec![Outbound {
                bytes: invite.into_bytes(),
                addr: target.source,
            }],
        })
    }

    /// Cross-wire the caller-side media of two calls (for originated control calls
    /// this connects the PBX-owned sides, bridging the two remote endpoints).
    pub fn control_bridge(&self, call_id_a: &str, call_id_b: &str) -> Result<(), CallControlError> {
        if call_id_a == call_id_b {
            return Err(CallControlError::SameCall);
        }
        let relay_a = self
            .call_relay(call_id_a)
            .ok_or_else(|| CallControlError::CallNotFound(call_id_a.to_string()))?;
        let relay_b = self
            .call_relay(call_id_b)
            .ok_or_else(|| CallControlError::CallNotFound(call_id_b.to_string()))?;
        let addr_a = relay_a
            .caller_addr_at(0, self.advertise_ip)
            .map_err(|error| CallControlError::RelayBind(error.to_string()))?;
        let addr_b = relay_b
            .caller_addr_at(0, self.advertise_ip)
            .map_err(|error| CallControlError::RelayBind(error.to_string()))?;
        relay_a.set_peer_at(0, true, addr_b);
        relay_b.set_peer_at(0, true, addr_a);
        debug!(call_id_a, call_id_b, "bridged control calls");
        Ok(())
    }

    /// Place a leg on hold (inactive SDP) or resume it (sendrecv SDP) via re-INVITE.
    pub fn control_hold(
        &self,
        call_id: &str,
        leg: Option<&str>,
        hold: bool,
    ) -> Result<Vec<Outbound>, CallControlError> {
        let key = self.select_leg_key(call_id, leg)?;
        let leg = self
            .dialogs
            .get(&key)
            .map(|entry| entry.clone())
            .ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))?;
        let base_sdp = leg
            .dialog
            .remote_sdp
            .clone()
            .ok_or(CallControlError::NoSdp)?;
        let direction = if hold { "inactive" } else { "sendrecv" };
        let offer = rewrite_sdp_direction(&base_sdp, direction);
        let target_uri = self.in_dialog_target(&leg);
        let cseq = leg.dialog.local_cseq + 1;
        let request = self.build_dialog_request(
            &leg,
            Method::Invite,
            &target_uri,
            cseq,
            Some(("application/sdp", offer.clone().into_bytes())),
            &[],
        );
        if let Some(mut current) = self.dialogs.get_mut(&key) {
            current.dialog.local_cseq = cseq;
            current.dialog.local_sdp = Some(offer);
        }
        self.pending_control.insert(
            key,
            PendingControl {
                method: "INVITE".to_string(),
                target_uri,
            },
        );
        Ok(vec![Outbound {
            bytes: request.into_bytes(),
            addr: leg.remote_addr,
        }])
    }

    /// Blind transfer: send REFER to the chosen leg's remote party.
    pub fn control_transfer(
        &self,
        call_id: &str,
        target: &str,
        leg: Option<&str>,
    ) -> Result<Vec<Outbound>, CallControlError> {
        let key = self.select_leg_key(call_id, leg)?;
        let leg = self
            .dialogs
            .get(&key)
            .map(|entry| entry.clone())
            .ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))?;
        let target_uri = self.in_dialog_target(&leg);
        let refer_to = if target.contains("sip:") {
            format!("<{target}>")
        } else {
            format!("<sip:{target}@{}>", self.bind_addr)
        };
        let cseq = leg.dialog.local_cseq + 1;
        let request = self.build_dialog_request(
            &leg,
            Method::Refer,
            &target_uri,
            cseq,
            None,
            &[("Refer-To", refer_to.as_str()), ("Refer-Sub", "false")],
        );
        if let Some(mut current) = self.dialogs.get_mut(&key) {
            current.dialog.local_cseq = cseq;
        }
        self.pending_control.insert(
            key,
            PendingControl {
                method: "REFER".to_string(),
                target_uri,
            },
        );
        Ok(vec![Outbound {
            bytes: request.into_bytes(),
            addr: leg.remote_addr,
        }])
    }

    /// Play a WAV file toward the chosen leg through the call's RTP relay.
    pub fn control_play(
        &self,
        call_id: &str,
        file: &str,
        leg: Option<&str>,
    ) -> Result<(), CallControlError> {
        let key = self.select_leg_key(call_id, leg)?;
        let leg = self
            .dialogs
            .get(&key)
            .map(|entry| entry.clone())
            .ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))?;
        let relay = leg
            .relay
            .clone()
            .or_else(|| self.call_relay(call_id))
            .ok_or(CallControlError::NoRelay)?;
        let payload = self.leg_payload_codec(&leg)?;
        let path = self
            .locate_audio_file(file)
            .ok_or_else(|| CallControlError::FileNotFound(file.to_string()))?;
        let bytes =
            std::fs::read(&path).map_err(|error| CallControlError::Audio(error.to_string()))?;
        let clip = AudioClip::from_wav(&bytes)
            .map_err(|error| CallControlError::Audio(error.to_string()))?;
        let to_caller = leg.dialog.role == DialogRole::Uas;
        let handle = relay
            .play_at(
                0,
                to_caller,
                Playlist::from_clip(clip, false).play(),
                payload,
            )
            .ok_or(CallControlError::NoRelay)?;
        if let Ok(mut handles) = leg.playback_handles.lock() {
            handles.push(handle);
        }
        Ok(())
    }

    /// Start recording the call into a WAV file (both legs, mono or stereo).
    pub fn control_record(
        &self,
        call_id: &str,
        file: &str,
        mode: &str,
    ) -> Result<(), CallControlError> {
        let relay = self
            .call_relay(call_id)
            .ok_or_else(|| CallControlError::CallNotFound(call_id.to_string()))?;
        let caller_payload = self
            .find_caller_key(call_id)
            .and_then(|key| self.dialogs.get(&key).map(|leg| leg.clone()))
            .and_then(|leg| self.leg_payload_codec(&leg).ok());
        let callee_payload = self
            .find_callee_keys(call_id)
            .into_iter()
            .next()
            .and_then(|key| self.dialogs.get(&key).map(|leg| leg.clone()))
            .and_then(|leg| self.leg_payload_codec(&leg).ok());
        let caller = caller_payload
            .or(callee_payload)
            .ok_or(CallControlError::NoCodec)?;
        let callee = callee_payload.unwrap_or(caller);
        let recording_mode = match mode.to_ascii_lowercase().as_str() {
            "" | "mono" => RecordingMode::Mono,
            "stereo" => RecordingMode::Stereo,
            other => return Err(CallControlError::InvalidMode(other.to_string())),
        };
        let path = self.recording_path(file);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        relay
            .record_at(0, &path, recording_mode, caller, callee)
            .ok_or(CallControlError::NoRelay)?;
        let mode_label = match recording_mode {
            RecordingMode::Mono => "mono",
            RecordingMode::Stereo => "stereo",
        };
        self.registry.send_event(Event::RecordingStarted {
            call_id: call_id.to_string(),
            path: path.display().to_string(),
            mode: mode_label.to_string(),
        });
        debug!(call_id, path = %path.display(), "control recording started");
        Ok(())
    }

    /// Consume responses to PBX-originated in-dialog requests (re-INVITE/REFER).
    pub(super) fn handle_pending_control_response(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        status_code: u16,
        cseq_method: Option<&str>,
        from_tag: Option<&str>,
        to_tag: Option<&str>,
    ) -> Option<Vec<Outbound>> {
        let mut matched_key = None;
        for tag in [from_tag, to_tag].into_iter().flatten() {
            let key = dialog_key(call_id, tag);
            if let Some(entry) = self.pending_control.get(&key) {
                if cseq_method.is_some_and(|method| entry.method.eq_ignore_ascii_case(method)) {
                    matched_key = Some(key);
                    break;
                }
            }
        }
        let key = matched_key?;
        if status_code < 200 {
            return Some(Vec::new());
        }
        let pending = self.pending_control.remove(&key).map(|(_, value)| value)?;
        if let Some(mut current) = self.dialogs.get_mut(&key) {
            if let Some(tag) = to_tag {
                current.dialog.remote_tag = Some(tag.to_string());
            }
            let has_sdp = msg
                .header("Content-Type")
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"));
            if has_sdp {
                current.dialog.remote_sdp = Some(String::from_utf8_lossy(&msg.body).to_string());
            }
        }
        self.emit_dialog(&key);
        if pending.method.eq_ignore_ascii_case("INVITE") {
            let ack_uri = response_contact_uri(msg).unwrap_or(pending.target_uri);
            let ack = self.build_ack_from_response(msg, &ack_uri);
            return Some(vec![Outbound {
                bytes: ack.into_bytes(),
                addr: peer,
            }]);
        }
        Some(Vec::new())
    }

    /// Handle responses for a server-side transfer leg created by AI `transfer=`.
    pub(super) fn handle_transfer_response(
        &self,
        source_key: &str,
        source_leg: &CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        status_code: u16,
        cseq_method: Option<&str>,
        to_tag: Option<&str>,
    ) -> Option<Vec<Outbound>> {
        if !source_leg.transfer_pending {
            return None;
        }
        if !cseq_method.is_some_and(|method| method.eq_ignore_ascii_case("INVITE")) {
            return Some(Vec::new());
        }
        if status_code < 200 {
            if let Some(mut leg) = self.dialogs.get_mut(source_key) {
                let _ = leg
                    .dialog
                    .uac_transition(UacEvent::Provisional(status_code));
            }
            self.emit_dialog(source_key);
            return Some(Vec::new());
        }
        if !(200..300).contains(&status_code) {
            if let Some(mut leg) = self.dialogs.get_mut(source_key) {
                let _ = leg
                    .dialog
                    .uac_transition(UacEvent::ErrorResponse(status_code));
            }
            self.remove_dialog(source_key);
            if let Some(mut caller) = self.dialogs.get_mut(&source_leg.peer_key) {
                caller.peer_key.clear();
            }
            self.emit_dialog(&source_leg.peer_key);
            debug!(call_id, status = status_code, "AI transfer failed");
            return Some(Vec::new());
        }
        let has_sdp = msg
            .header("Content-Type")
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"));
        {
            let Some(mut leg) = self.dialogs.get_mut(source_key) else {
                return Some(Vec::new());
            };
            if let Some(tag) = to_tag {
                leg.dialog.remote_tag = Some(tag.to_string());
            }
            if has_sdp {
                leg.dialog.remote_sdp = Some(String::from_utf8_lossy(&msg.body).to_string());
            }
            let _ = leg.dialog.uac_transition(UacEvent::Success);
        }
        self.emit_dialog(source_key);
        if has_sdp {
            if let Some(answer) = SdpSession::parse(&msg.body) {
                if let Some(relay) = source_leg.relay.clone() {
                    for endpoint in answer.media_endpoints().unwrap_or_default() {
                        relay.set_peer_at(endpoint.index, false, endpoint.addr);
                    }
                    let caller_payload = self
                        .dialogs
                        .get(&source_leg.peer_key)
                        .and_then(|leg| leg.dialog.remote_sdp.clone())
                        .and_then(|sdp| SdpSession::parse(sdp.as_bytes()))
                        .and_then(|session| {
                            session
                                .media
                                .iter()
                                .find(|media| media.kind == "audio")
                                .and_then(|media| negotiation::choose_codec(&media.codec_formats()))
                        });
                    let callee_payload = negotiation::chosen_from_answer(&answer, 0);
                    if let (Some(caller), Some(callee)) = (caller_payload, callee_payload) {
                        if let Err(error) = relay.set_codecs_at(0, Some(caller), Some(callee)) {
                            debug!(call_id, %error, "AI transfer codec setup failed");
                        }
                    }
                }
            }
        }
        let ack_uri = response_contact_uri(msg)
            .or_else(|| source_leg.dialog.target.clone())
            .unwrap_or_else(|| "sip:unknown".to_string());
        let ack = self.build_ack_from_response(msg, &ack_uri);
        debug!(call_id, "AI transfer answered; bridging caller to target");
        Some(vec![Outbound {
            bytes: ack.into_bytes(),
            addr: peer,
        }])
    }

    /// Handle responses for a control-originated single-leg call (empty peer key).
    pub(super) fn handle_control_call_response(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        status_code: u16,
        cseq_method: Option<&str>,
        source_key: &str,
    ) -> Option<Vec<Outbound>> {
        let source_leg = self.dialogs.get(source_key).map(|leg| leg.clone())?;
        if !source_leg.peer_key.is_empty() {
            return None;
        }
        let is_invite = cseq_method.is_some_and(|method| method.eq_ignore_ascii_case("INVITE"));
        if status_code < 200 {
            if is_invite {
                if let Some(mut leg) = self.dialogs.get_mut(source_key) {
                    let _ = leg
                        .dialog
                        .uac_transition(UacEvent::Provisional(status_code));
                }
                self.emit_dialog(source_key);
            }
            return Some(Vec::new());
        }
        if !(200..300).contains(&status_code) {
            if is_invite {
                if let Some(mut leg) = self.dialogs.get_mut(source_key) {
                    let _ = leg
                        .dialog
                        .uac_transition(UacEvent::ErrorResponse(status_code));
                }
                self.registry
                    .set_call_state(call_id.to_string(), CallState::Terminated);
                if let Some((_, removed)) = self.remove_dialog(source_key) {
                    SipHandler::stop_leg_playback(&removed);
                }
            }
            return Some(Vec::new());
        }
        if !is_invite {
            return Some(Vec::new());
        }
        let has_sdp = msg
            .header("Content-Type")
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"));
        {
            let Some(mut leg) = self.dialogs.get_mut(source_key) else {
                return Some(Vec::new());
            };
            if let Some(tag) = msg.header("To").and_then(extract_tag) {
                leg.dialog.remote_tag = Some(tag);
            }
            if has_sdp {
                leg.dialog.remote_sdp = Some(String::from_utf8_lossy(&msg.body).to_string());
            }
            let _ = leg.dialog.uac_transition(UacEvent::Success);
        }
        self.emit_dialog(source_key);
        if has_sdp {
            if let Some(session) = SdpSession::parse(&msg.body) {
                if let Some(relay) = source_leg.relay.clone() {
                    for endpoint in session.media_endpoints().unwrap_or_default() {
                        relay.set_peer_at(endpoint.index, false, endpoint.addr);
                    }
                }
            }
        }
        self.registry
            .set_call_state(call_id.to_string(), CallState::Established);
        let ack_uri = response_contact_uri(msg)
            .or_else(|| source_leg.dialog.target.clone())
            .unwrap_or_else(|| "sip:unknown".to_string());
        let ack = self.build_ack_from_response(msg, &ack_uri);
        debug!(call_id = %call_id, "control-originated call answered");
        Some(vec![Outbound {
            bytes: ack.into_bytes(),
            addr: peer,
        }])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::parse_message;

    #[test]
    fn rewrites_media_direction_and_preserves_other_lines() {
        let sdp = "v=0\r\n\
                   c=IN IP4 127.0.0.1\r\n\
                   m=audio 4000 RTP/AVP 0\r\n\
                   a=sendrecv\r\n";
        let hold = rewrite_sdp_direction(sdp, "inactive");
        assert!(hold.contains("a=inactive"));
        assert!(!hold.contains("a=sendrecv"));
        assert!(hold.contains("m=audio 4000 RTP/AVP 0"));
        let no_direction = "m=audio 4000 RTP/AVP 0\r\n";
        let hold = rewrite_sdp_direction(no_direction, "sendrecv");
        assert!(hold.contains("a=sendrecv"));
    }

    #[test]
    fn extracts_contact_uri_from_response() {
        let response: SipMessage = parse_message(
            b"SIP/2.0 200 OK\r\nVia: SIP/2.0/UDP 127.0.0.1:5060;branch=x\r\nFrom: <sip:a@h>;tag=1\r\nTo: <sip:b@h>;tag=2\r\nCall-ID: c\r\nCSeq: 1 INVITE\r\nContact: \"Bob\" <sip:bob@127.0.0.1:5800>;expires=60\r\nContent-Length: 0\r\n\r\n",
        )
        .expect("response parses");
        assert_eq!(
            response_contact_uri(&response).as_deref(),
            Some("sip:bob@127.0.0.1:5800")
        );
    }
}
