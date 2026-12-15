//! Request dispatcher and B2BUA signaling bridge with RFC 3261 dialog state machine.
//!
//! This module implements a Back-to-Back User Agent (B2BUA) that maintains
//! separate dialogs for each call leg (caller and callee) with proper state
//! transitions per RFC 3261.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use dashmap::DashMap;
use fastrand;
use pbx_core::events::Event;
use pbx_core::model::{
    CallSession, CallState, Dialog, DialogRole, Endpoint, Transport, UacEvent, UasEvent,
};
use pbx_core::registry::Registry;
use pbx_media::{rewrite_sdp, RtpRelay};
use tracing::{debug, trace, warn};

use crate::message::{
    cseq_method, new_branch, parse_message, response_to, uri_user, Method, SipMessage,
    DEFAULT_EXPIRES,
};

/// A datagram to emit in response to a handled message.
pub struct Outbound {
    pub bytes: Vec<u8>,
    pub addr: SocketAddr,
}

/// Internal call leg representation with dialog state and media relay.
#[derive(Clone)]
struct CallLeg {
    /// The dialog for this leg (UAS for caller, UAC for callee)
    dialog: Dialog,
    /// Remote socket address for this leg
    remote_addr: SocketAddr,
    /// RTP relay for media (shared between legs)
    relay: Option<Arc<RtpRelay>>,
}

/// Dialog key: Call-ID + local tag (our tag for this leg)
fn dialog_key(call_id: &str, local_tag: &str) -> String {
    format!("{};{}", call_id, local_tag)
}

/// Extract tag from From/To header value.
fn extract_tag(header: &str) -> Option<String> {
    // Format: "Name <sip:user@host>;tag=abc123"
    header
        .split(';')
        .find_map(|part| part.trim().strip_prefix("tag="))
        .map(|s| s.trim_end_matches('>').to_string())
}

/// Extract the tag parameter from a SIP URI parameter string.
pub struct SipHandler {
    registry: Registry,
    /// Active dialogs, keyed by Call-ID + local tag
    dialogs: DashMap<String, CallLeg>,
    bind_addr: SocketAddr,
    media_bind_ip: IpAddr,
    advertise_ip: IpAddr,
}

impl SipHandler {
    pub fn new(
        registry: Registry,
        bind_addr: SocketAddr,
        media_bind_ip: IpAddr,
        advertise_ip: IpAddr,
    ) -> Self {
        Self {
            registry,
            dialogs: DashMap::new(),
            bind_addr,
            media_bind_ip,
            advertise_ip,
        }
    }

    pub async fn handle_with_media(&self, bytes: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        let mut out = self.handle(bytes, peer);
        let Ok(mut msg) = parse_message(bytes) else {
            return out;
        };
        let Some(call_id) = msg.header("Call-ID").map(str::to_owned) else {
            return out;
        };
        let is_offer = msg.method() == Some(&Method::Invite) && msg.is_request();
        let is_answer = !msg.is_request()
            && msg
                .status_code()
                .is_some_and(|code| (200..300).contains(&code))
            && cseq_method(&msg) == Some(Method::Invite);
        if !is_offer && !is_answer {
            return out;
        }
        let Some((body, content_type)) = (|| {
            let content_type = msg.header("Content-Type")?;
            content_type
                .to_ascii_lowercase()
                .starts_with("application/sdp")
                .then_some((msg.body.clone(), content_type.to_string()))
        })() else {
            return out;
        };
        if body.is_empty() {
            return out;
        }

        let Some(rtp_peer) = pbx_media::sdp_audio_addr(&body) else {
            return out;
        };

        // Find the dialog for this call leg
        let from_tag = msg.header("From").and_then(extract_tag);
        let to_tag = msg.header("To").and_then(extract_tag);
        let is_response = !msg.is_request();

        // For responses, the local tag is in To header (our tag as UAS/UAC)
        // For requests, the local tag is in From header (our tag as UAC/UAS)
        let local_tag = if is_response {
            to_tag.or(from_tag)
        } else {
            from_tag.or(to_tag)
        };

        let Some(local_tag) = local_tag else {
            return out;
        };
        let key = dialog_key(&call_id, &local_tag);

        let Some(mut leg) = self.dialogs.get_mut(&key) else {
            return out;
        };

        let relay = if let Some(relay) = leg.relay.clone() {
            relay
        } else if is_offer && leg.dialog.role == DialogRole::Uac {
            // We're UAC sending INVITE - create relay
            match RtpRelay::bind(self.media_bind_ip).await {
                Ok(relay) => {
                    let relay = Arc::new(relay);
                    leg.relay = Some(relay.clone());
                    relay
                }
                Err(error) => {
                    warn!(%error, %call_id, "failed to bind RTP relay");
                    return out;
                }
            }
        } else {
            return out;
        };

        let relay_addr = if leg.dialog.role == DialogRole::Uac {
            relay.caller_addr(self.advertise_ip)
        } else {
            relay.callee_addr(self.advertise_ip)
        };
        let Ok(relay_addr) = relay_addr else {
            return out;
        };
        let Some(rewritten) = rewrite_sdp(&body, self.advertise_ip, relay_addr) else {
            return out;
        };
        relay.set_peer(leg.dialog.role == DialogRole::Uac, rtp_peer);
        msg.body = rewritten;
        msg.set_header("Content-Type", &content_type);
        msg.set_header("Content-Length", &msg.body.len().to_string());
        let packet = msg.into_bytes();
        let dest = leg.remote_addr;
        if let Some(target) = out.iter_mut().find(|item| item.addr == dest) {
            target.bytes = packet;
        }
        out
    }

    /// Handle one inbound datagram and produce zero or more outbound datagrams.
    /// Never panics on malformed input.
    pub fn handle(&self, bytes: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        let msg = match parse_message(bytes) {
            Ok(m) => m,
            Err(e) => {
                trace!(error = %e, peer = %peer, "dropping malformed datagram");
                return Vec::new();
            }
        };

        if !msg.is_request() {
            return self.handle_response(&msg, peer);
        }

        let Some(method) = msg.method() else {
            return Vec::new();
        };

        match method {
            Method::Register => self.handle_register(&msg, peer),
            Method::Options => {
                let mut resp = response_to(&msg, 200, "OK");
                resp.set_header("Allow", "INVITE, ACK, BYE, CANCEL, OPTIONS, REGISTER");
                resp.set_header("Server", "Rusterisk/0.1");
                vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }]
            }
            Method::Invite => self.handle_invite(&msg, peer),
            Method::Ack | Method::Bye | Method::Cancel | Method::Refer => {
                self.handle_in_dialog_request(&msg, peer)
            }
            _ => self.reject(&msg, peer, 501, "Not Implemented"),
        }
    }

    fn handle_register(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
        let Some(to) = msg.header("To") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(aor) = uri_user(to) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };

        let contact = msg.header("Contact").unwrap_or("").to_string();
        let expires = msg
            .header("Expires")
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_EXPIRES);

        let mut resp = response_to(msg, 200, "OK");
        resp.set_header("Server", "Rusterisk/0.1");

        if expires == 0 {
            self.registry.unregister(&aor);
            resp.set_header("Expires", "0");
            debug!(aor = %aor, "endpoint unregistered");
        } else {
            let endpoint = Endpoint {
                aor: aor.clone(),
                contact,
                transport: Transport::Udp,
                source: peer,
                expires,
                registered_at: std::time::SystemTime::now(),
            };
            if let Err(e) = self.registry.register(endpoint) {
                warn!(error = %e, aor = %aor, "register failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
            resp.set_header("Expires", &expires.to_string());
            if let Some(c) = msg.header("Contact") {
                resp.set_header("Contact", c);
            }
            debug!(aor = %aor, expires, "endpoint registered");
        }

        vec![Outbound {
            bytes: resp.into_bytes(),
            addr: peer,
        }]
    }

    fn handle_invite(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
        let Some(call_id) = msg.header("Call-ID") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(request_uri) = msg.request_uri() else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(target) = uri_user(request_uri) else {
            return self.reject(msg, peer, 484, "Address Incomplete");
        };

        // Check for Replaces header (RFC 3891) - call pickup
        if let Some(replaces) = msg.header("Replaces") {
            return self.handle_replaces_invite(msg, peer, call_id, replaces);
        }

        let callee = match self.registry.lookup(&target) {
            Ok(ep) => ep,
            Err(pbx_core::CoreError::EndpointNotFound(_)) => {
                debug!(target = %target, "callee not registered");
                return self.reject(msg, peer, 404, "Not Found");
            }
            Err(e) => {
                warn!(error = %e, "callee lookup failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
        };

        // Extract tags
        let from_tag = msg.header("From").and_then(extract_tag).unwrap_or_default();
        let remote_cseq = msg
            .header("CSeq")
            .and_then(|c| c.split_whitespace().next())
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(1);

        // Create UAS dialog for caller leg (we're the server for the caller)
        let our_tag = format!("rustr{}", fastrand::u64(..));
        let mut uas_dialog = Dialog::new_uas(
            call_id.to_string(),
            from_tag.clone(),
            remote_cseq,
            our_tag.clone(),
        );

        // Store SDP if present
        if let Some(body) = msg
            .header("Content-Type")
            .filter(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .map(|_| String::from_utf8_lossy(&msg.body).to_string())
        {
            uas_dialog.remote_sdp = Some(body);
        }

        // Store target and route set from Record-Route
        if let Some(rr) = msg.header("Record-Route") {
            uas_dialog.route_set.push(rr.to_string());
        }

        // Insert caller leg (UAS)
        let caller_key = dialog_key(call_id, &our_tag);
        self.dialogs.insert(
            caller_key.clone(),
            CallLeg {
                dialog: uas_dialog,
                remote_addr: peer,
                relay: None,
            },
        );

        // Send 100 Trying to caller
        let trying = response_to(msg, 100, "Trying");
        debug!(call_id = %call_id, from = %peer, "invite received, sending 100 Trying");

        // Now create UAC dialog for callee leg (we're the client for the callee)
        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let session = CallSession::new(call_id.to_string(), from_aor, target.clone());
        self.registry.create_call(session);
        self.registry
            .set_call_state(call_id.to_string(), CallState::Trying);

        // Create UAC dialog for callee leg
        let uac_dialog = Dialog::new_uac(
            call_id.to_string(),
            our_tag.clone(), // Use same tag for correlation
            remote_cseq + 1, // Our CSeq starts at 1 for outbound
        );

        // Note: We use same local tag for both legs, but different keys won't work
        // We'll use a composite key for the callee leg
        let callee_leg_key = format!("{}:callee", caller_key);

        self.dialogs.insert(
            callee_leg_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: callee.source,
                relay: None,
            },
        );

        // Forward INVITE to callee
        let mut fwd = msg.clone();
        fwd.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            ),
        );
        fwd.push_header("Record-Route", &format!("<sip:{};lr>", self.bind_addr));
        fwd.set_header("Max-Forwards", "70");
        // Update From tag to our tag for the callee leg
        if let Some(from_hdr) = fwd.header("From") {
            let new_from = if from_hdr.contains(";tag=") {
                from_hdr.replacen(";tag=", &format!(";tag={}", our_tag), 1)
            } else {
                format!("{};tag={}", from_hdr, our_tag)
            };
            fwd.set_header("From", &new_from);
        }

        vec![
            Outbound {
                bytes: fwd.into_bytes(),
                addr: callee.source,
            },
            Outbound {
                bytes: trying.into_bytes(),
                addr: peer,
            },
        ]
    }

    /// Handle INVITE with Replaces header (RFC 3891) - call pickup.
    fn handle_replaces_invite(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        replaces: &str,
    ) -> Vec<Outbound> {
        let mut out = Vec::new();

        // Parse Replaces header: call-id;to-tag=xxx;from-tag=yyy
        let mut replaces_call_id = String::new();
        let mut to_tag = String::new();
        let mut from_tag = String::new();

        for part in replaces.split(';') {
            let part = part.trim();
            if part.starts_with("to-tag=") {
                to_tag = part
                    .strip_prefix("to-tag=")
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
            } else if part.starts_with("from-tag=") {
                from_tag = part
                    .strip_prefix("from-tag=")
                    .unwrap_or("")
                    .trim_matches('"')
                    .to_string();
            } else if replaces_call_id.is_empty() && !part.is_empty() {
                replaces_call_id = part.to_string();
            }
        }

        if replaces_call_id.is_empty() || to_tag.is_empty() || from_tag.is_empty() {
            debug!(call_id = %call_id, replaces = %replaces, "Invalid Replaces header");
            let err = response_to(msg, 400, "Bad Request");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        let target_key = dialog_key(&replaces_call_id, &to_tag);
        let Some(target_leg) = self.dialogs.get(&target_key) else {
            debug!(replaces_call_id = %replaces_call_id, to_tag = %to_tag, "Dialog to replace not found");
            let err = response_to(msg, 481, "Call/Transaction Does Not Exist");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        };

        if target_leg.dialog.remote_tag.as_deref() != Some(&from_tag) {
            debug!(expected_from_tag = %from_tag, actual_from_tag = ?target_leg.dialog.remote_tag, "Replaces from-tag mismatch");
            let err = response_to(msg, 481, "Call/Transaction Does Not Exist");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        if target_leg.dialog.state == CallState::Terminated {
            debug!(replaces_call_id = %replaces_call_id, "Cannot replace terminated dialog");
            let err = response_to(msg, 481, "Call/Transaction Does Not Exist");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        // Send BYE to remote party of picked-up call
        let mut bye = crate::message::SipMessage::new_request(
            crate::message::Method::Bye,
            target_leg.dialog.target.as_deref().unwrap_or("sip:unknown"),
        );
        bye.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                crate::message::new_branch()
            ),
        );
        bye.set_header("Max-Forwards", "70");
        bye.set_header(
            "From",
            &format!(
                "<sip:{}@{};tag={}>",
                target_leg.dialog.remote_tag.as_deref().unwrap_or("unknown"),
                self.bind_addr,
                target_leg.dialog.local_tag
            ),
        );
        bye.set_header(
            "To",
            &format!(
                "<sip:{}@{};tag={}>",
                target_leg.dialog.remote_tag.as_deref().unwrap_or("unknown"),
                self.bind_addr,
                target_leg.dialog.remote_tag.as_deref().unwrap_or("")
            ),
        );
        bye.set_header("Call-ID", &target_leg.dialog.call_id);
        bye.set_header("CSeq", &format!("{} BYE", target_leg.dialog.local_cseq + 1));

        out.push(Outbound {
            bytes: bye.into_bytes(),
            addr: target_leg.remote_addr,
        });

        let other_key = if target_key.contains(":callee") {
            target_key.replace(":callee", "")
        } else {
            format!("{}:callee", target_key)
        };
        if let Some(other_leg) = self.dialogs.get(&other_key) {
            let mut bye2 = crate::message::SipMessage::new_request(
                crate::message::Method::Bye,
                other_leg.dialog.target.as_deref().unwrap_or("sip:unknown"),
            );
            bye2.push_header(
                "Via",
                &format!(
                    "SIP/2.0/UDP {};branch={};rport",
                    self.bind_addr,
                    crate::message::new_branch()
                ),
            );
            bye2.set_header("Max-Forwards", "70");
            bye2.set_header(
                "From",
                &format!(
                    "<sip:{}@{};tag={}>",
                    other_leg.dialog.remote_tag.as_deref().unwrap_or("unknown"),
                    self.bind_addr,
                    other_leg.dialog.local_tag
                ),
            );
            bye2.set_header(
                "To",
                &format!(
                    "<sip:{}@{};tag={}>",
                    other_leg.dialog.remote_tag.as_deref().unwrap_or("unknown"),
                    self.bind_addr,
                    other_leg.dialog.remote_tag.as_deref().unwrap_or("")
                ),
            );
            bye2.set_header("Call-ID", &other_leg.dialog.call_id);
            bye2.set_header("CSeq", &format!("{} BYE", other_leg.dialog.local_cseq + 1));

            out.push(Outbound {
                bytes: bye2.into_bytes(),
                addr: other_leg.remote_addr,
            });
            self.dialogs.remove(&other_key);
        }

        self.dialogs.remove(&target_key);

        // Handle new INVITE as normal call
        let Some(request_uri) = msg.request_uri() else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(target) = uri_user(request_uri) else {
            return self.reject(msg, peer, 484, "Address Incomplete");
        };

        let callee = match self.registry.lookup(&target) {
            Ok(ep) => ep,
            Err(pbx_core::CoreError::EndpointNotFound(_)) => {
                debug!(target = %target, "callee not registered");
                return self.reject(msg, peer, 404, "Not Found");
            }
            Err(e) => {
                warn!(error = %e, "callee lookup failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
        };

        let from_tag_new = msg.header("From").and_then(extract_tag).unwrap_or_default();
        let remote_cseq = msg
            .header("CSeq")
            .and_then(|c| c.split_whitespace().next())
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(1);

        let our_tag = format!("rustr{}", fastrand::u64(..));
        let mut uas_dialog = Dialog::new_uas(
            call_id.to_string(),
            from_tag_new.clone(),
            remote_cseq,
            our_tag.clone(),
        );

        if let Some(body) = msg
            .header("Content-Type")
            .filter(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .map(|_| String::from_utf8_lossy(&msg.body).to_string())
        {
            uas_dialog.remote_sdp = Some(body);
        }

        if let Some(rr) = msg.header("Record-Route") {
            uas_dialog.route_set.push(rr.to_string());
        }

        let caller_key = dialog_key(call_id, &our_tag);
        self.dialogs.insert(
            caller_key.clone(),
            CallLeg {
                dialog: uas_dialog,
                remote_addr: peer,
                relay: None,
            },
        );

        let trying = response_to(msg, 100, "Trying");
        debug!(call_id = %call_id, from = %peer, "replaces invite received, sending 100 Trying");

        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let session = CallSession::new(call_id.to_string(), from_aor, target.clone());
        self.registry.create_call(session);
        self.registry
            .set_call_state(call_id.to_string(), CallState::Trying);

        let uac_dialog = Dialog::new_uac(call_id.to_string(), our_tag.clone(), remote_cseq + 1);

        let callee_leg_key = format!("{}:callee", caller_key);

        self.dialogs.insert(
            callee_leg_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: callee.source,
                relay: None,
            },
        );

        let mut fwd = msg.clone();
        fwd.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                crate::message::new_branch()
            ),
        );
        fwd.push_header("Record-Route", &format!("<sip:{};lr>", self.bind_addr));
        fwd.set_header("Max-Forwards", "70");
        if let Some(from_hdr) = fwd.header("From") {
            let new_from = if from_hdr.contains(";tag=") {
                from_hdr.replacen(";tag=", &format!(";tag={}", our_tag), 1)
            } else {
                format!("{}{};tag={}", from_hdr, "", our_tag)
            };
            fwd.set_header("From", &new_from);
        }

        out.push(Outbound {
            bytes: trying.into_bytes(),
            addr: peer,
        });
        out.push(Outbound {
            bytes: fwd.into_bytes(),
            addr: callee.source,
        });

        debug!(call_id = %call_id, replaces_call_id = %replaces_call_id, "Call pickup (Replaces) handled");
        out
    }

    fn handle_response(&self, msg: &SipMessage, _peer: SocketAddr) -> Vec<Outbound> {
        let Some(call_id) = msg.header("Call-ID") else {
            return Vec::new();
        };
        let Some(status_code) = msg.status_code() else {
            return Vec::new();
        };
        let Some(cseq) = msg.header("CSeq") else {
            return Vec::new();
        };
        let cseq_method = cseq.split_whitespace().nth(1);
        let cseq_num = cseq
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<u32>().ok());

        let from_tag = msg.header("From").and_then(extract_tag);
        let to_tag = msg.header("To").and_then(extract_tag);

        // Find the dialog - for responses, our tag is in To header
        let local_tag = to_tag.or(from_tag);
        let Some(local_tag) = local_tag else {
            return Vec::new();
        };
        let key = dialog_key(call_id, &local_tag);

        let Some(mut leg) = self.dialogs.get_mut(&key) else {
            trace!(call_id = %call_id, tag = %local_tag, "no dialog for response");
            return Vec::new();
        };

        // Validate CSeq
        if let Some(num) = cseq_num {
            if let Err(e) = leg.dialog.validate_cseq(cseq_method.unwrap_or(""), num) {
                trace!(call_id = %call_id, error = %e, "CSeq validation failed");
                return Vec::new();
            }
        }

        // Determine if this is a provisional, success, or error response
        let mut out = Vec::new();

        match leg.dialog.role {
            DialogRole::Uas => {
                // We're UAS - we sent this response
                // This shouldn't happen in handle_response for UAS (we generate responses)
                trace!(call_id = %call_id, "unexpected response for UAS dialog");
            }
            DialogRole::Uac => {
                // We're UAC - we received this response
                let event = if status_code < 200 {
                    UacEvent::Provisional(status_code)
                } else if status_code < 300 {
                    UacEvent::Success
                } else {
                    UacEvent::ErrorResponse(status_code)
                };

                if let Ok(new_state) = leg.dialog.uac_transition(event) {
                    debug!(call_id = %call_id, new_state = ?new_state, "UAC dialog transition");
                    self.registry.set_call_state(call_id.to_string(), new_state);

                    // Forward response upstream (to caller)
                    let mut fwd = msg.clone();
                    // Strip our Via
                    if let Some(idx) = fwd
                        .headers
                        .iter()
                        .position(|h| h.name.eq_ignore_ascii_case("Via"))
                    {
                        fwd.headers.remove(idx);
                    }
                    out.push(Outbound {
                        bytes: fwd.into_bytes(),
                        addr: leg.remote_addr,
                    });

                    // If 2xx, dialog is established - send ACK
                    if (200..300).contains(&status_code) {
                        // ACK will be handled by handle_in_dialog_request
                    }
                }
            }
        }

        out
    }

    fn handle_in_dialog_request(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
        let Some(call_id) = msg.header("Call-ID") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(method) = msg.method() else {
            return Vec::new();
        };
        let Some(cseq) = msg.header("CSeq") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let cseq_method = cseq.split_whitespace().nth(1);
        let cseq_num = cseq
            .split_whitespace()
            .next()
            .and_then(|n| n.parse::<u32>().ok());

        let from_tag = msg.header("From").and_then(extract_tag);
        let to_tag = msg.header("To").and_then(extract_tag);

        // For in-dialog requests, our tag is in To header (as UAS) or From header (as UAC)
        // Try both
        let mut leg_opt = None;
        let mut leg_key = String::new();

        if let Some(tag) = to_tag {
            let key = dialog_key(call_id, &tag);
            if let Some(leg) = self.dialogs.get_mut(&key) {
                leg_opt = Some(leg);
                leg_key = key;
            }
        }
        if leg_opt.is_none() {
            if let Some(tag) = from_tag {
                let key = dialog_key(call_id, &tag);
                if let Some(leg) = self.dialogs.get_mut(&key) {
                    leg_opt = Some(leg);
                    leg_key = key;
                }
            }
        }

        let Some(mut leg) = leg_opt else {
            // Check if it's an ACK for a dialog that was terminated
            if *method == Method::Ack {
                trace!(call_id = %call_id, "ACK for unknown dialog; ignoring");
                return Vec::new();
            }
            return self.reject(msg, peer, 481, "Call/Transaction Does Not Exist");
        };

        // Validate CSeq
        if let Some(num) = cseq_num {
            if let Err(e) = leg.dialog.validate_cseq(cseq_method.unwrap_or(""), num) {
                trace!(call_id = %call_id, error = %e, "CSeq validation failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
        }

        let mut out = Vec::new();

        // Check if this is a re-INVITE (INVITE within an established dialog)
        let is_reinvite = *method == Method::Invite && leg.dialog.state == CallState::Established;

        match method {
            Method::Invite if is_reinvite => {
                // Handle re-INVITE (hold/resume, codec renegotiation)
                out.extend(self.handle_reinvite(&mut leg, msg, peer, &leg_key));
            }
            Method::Ack => {
                // ACK doesn't change dialog state, just forward
                let mut fwd = msg.clone();
                strip_top(&mut fwd, "Route");
                out.push(Outbound {
                    bytes: fwd.into_bytes(),
                    addr: leg.remote_addr,
                });
            }
            Method::Bye => {
                // Handle BYE - terminate dialog
                let event = if peer == leg.remote_addr {
                    UasEvent::ByeReceived
                } else {
                    UasEvent::ByeSent
                };

                if let Ok(new_state) = leg.dialog.uas_transition(event) {
                    debug!(call_id = %call_id, new_state = ?new_state, "dialog terminated by BYE");
                    self.registry.set_call_state(call_id.to_string(), new_state);

                    // Send 200 OK
                    let ok = response_to(msg, 200, "OK");
                    out.push(Outbound {
                        bytes: ok.into_bytes(),
                        addr: peer,
                    });

                    // Forward BYE to other leg
                    let mut fwd = msg.clone();
                    strip_top(&mut fwd, "Route");
                    out.push(Outbound {
                        bytes: fwd.into_bytes(),
                        addr: leg.remote_addr,
                    });

                    // Remove both dialogs
                    self.dialogs.remove(&leg_key);
                    // Also remove the other leg (caller/callee)
                    let other_key = if leg_key.contains(":callee") {
                        leg_key.replace(":callee", "")
                    } else {
                        format!("{}:callee", leg_key)
                    };
                    self.dialogs.remove(&other_key);
                }
            }
            Method::Cancel => {
                // CANCEL only applies to pending INVITE
                if leg.dialog.state == CallState::Trying
                    || leg.dialog.state == CallState::Proceeding
                    || leg.dialog.state == CallState::Ringing
                {
                    // Send 200 OK for CANCEL
                    let ok = response_to(msg, 200, "OK");
                    out.push(Outbound {
                        bytes: ok.into_bytes(),
                        addr: peer,
                    });

                    // Send 487 to the INVITE
                    let mut cancel_resp = response_to(msg, 487, "Request Terminated");
                    cancel_resp.set_header("CSeq", cseq);
                    out.push(Outbound {
                        bytes: cancel_resp.into_bytes(),
                        addr: leg.remote_addr,
                    });

                    // Transition to terminated
                    let _ = leg.dialog.uas_transition(UasEvent::SendErrorResponse(487));
                    self.registry
                        .set_call_state(call_id.to_string(), CallState::Terminated);

                    // Clean up
                    self.dialogs.remove(&leg_key);
                    let other_key = if leg_key.contains(":callee") {
                        leg_key.replace(":callee", "")
                    } else {
                        format!("{}:callee", leg_key)
                    };
                    self.dialogs.remove(&other_key);
                }
            }
            Method::Refer => {
                // Handle REFER (RFC 3515) - blind transfer
                out.extend(self.handle_refer(&mut leg, msg, peer, &leg_key));
            }
            Method::Info => {
                // Handle SIP INFO for DTMF (RFC 4733)
                out.extend(self.handle_info(&mut leg, msg, peer, call_id));
            }
            Method::Update => {
                // Handle UPDATE (RFC 4028) - session refresh
                out.extend(self.handle_update(&mut leg, msg, peer, call_id));
            }
            Method::Prack => {
                // Handle PRACK (RFC 3262) - reliable provisional response acknowledgement
                out.extend(self.handle_prack(&mut leg, msg, peer, call_id));
            }
            _ => {
                // Forward other requests (re-INVITE, INFO, etc.)
                let mut fwd = msg.clone();
                strip_top(&mut fwd, "Route");
                out.push(Outbound {
                    bytes: fwd.into_bytes(),
                    addr: leg.remote_addr,
                });
            }
        }

        out
    }

    /// Handle re-INVITE for hold/resume and codec renegotiation.
    fn handle_reinvite(
        &self,
        leg: &mut CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        _leg_key: &str,
    ) -> Vec<Outbound> {
        let call_id = leg.dialog.call_id.clone();
        let mut out = Vec::new();

        // Check if SDP is present
        let has_sdp = msg
            .header("Content-Type")
            .map(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .unwrap_or(false);

        if has_sdp {
            // Parse SDP for hold/resume detection
            let body = String::from_utf8_lossy(&msg.body);
            let hold_state = Self::detect_hold_state(&body);

            debug!(call_id = %call_id, hold_state = ?hold_state, "re-INVITE received");

            // Update local SDP in dialog
            leg.dialog.local_sdp = Some(body.to_string());

            // Generate SDP answer based on hold state
            let answer_sdp = Self::generate_sdp_answer(&body, hold_state, &leg.dialog);
            leg.dialog.remote_sdp = Some(answer_sdp.clone());

            // Create 200 OK with SDP answer
            let mut ok = response_to(msg, 200, "OK");
            ok.set_header("Content-Type", "application/sdp");
            ok.body = answer_sdp.into_bytes();
            ok.set_header("Content-Length", &ok.body.len().to_string());
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward re-INVITE to other leg
            let mut fwd = msg.clone();
            strip_top(&mut fwd, "Route");
            out.push(Outbound {
                bytes: fwd.into_bytes(),
                addr: leg.remote_addr,
            });
        } else {
            // re-INVITE without SDP - reject with 488
            debug!(call_id = %call_id, "re-INVITE without SDP rejected");
            let err = response_to(msg, 488, "Not Acceptable Here");
            out.push(Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            });
        }

        out
    }

    /// Handle REFER (RFC 3515) - blind or attended transfer.
    /// Extracts Refer-To header, sends 202 Accepted, and initiates new INVITE to target.
    /// If Refer-Sub header indicates attended transfer, creates a subscription and sends NOTIFY.
    fn handle_refer(
        &self,
        leg: &mut CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        _leg_key: &str,
    ) -> Vec<Outbound> {
        let call_id = leg.dialog.call_id.clone();
        let mut out = Vec::new();

        // Extract Refer-To header
        let Some(refer_to) = msg.header("Refer-To") else {
            debug!(call_id = %call_id, "REFER without Refer-To header");
            let err = response_to(msg, 400, "Bad Request");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        };

        // Check for Refer-Sub header (RFC 3515 Section 4.1)
        // If absent or "false", implicit subscription is created for attended transfer
        // If "true", no subscription (blind transfer)
        let refer_sub = msg.header("Refer-Sub").unwrap_or("false");
        let attended_transfer = !refer_sub.eq_ignore_ascii_case("true");

        // Parse target from Refer-To (format: <sip:user@host> or sip:user@host)
        let target_uri = refer_to.trim();
        let target_uri = target_uri.strip_prefix('<').unwrap_or(target_uri);
        let target_uri = target_uri.strip_suffix('>').unwrap_or(target_uri);
        let Some(target_aor) = crate::message::uri_user(target_uri) else {
            debug!(call_id = %call_id, refer_to = %refer_to, "Invalid Refer-To URI");
            let err = response_to(msg, 400, "Bad Request");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        };

        // Look up target endpoint
        let target_ep = match self.registry.lookup(&target_aor) {
            Ok(ep) => ep,
            Err(pbx_core::CoreError::EndpointNotFound(_)) => {
                debug!(call_id = %call_id, target = %target_aor, "Transfer target not registered");
                let err = response_to(msg, 404, "Not Found");
                return vec![Outbound {
                    bytes: err.into_bytes(),
                    addr: peer,
                }];
            }
            Err(e) => {
                warn!(error = %e, "Target lookup failed");
                let err = response_to(msg, 500, "Server Internal Error");
                return vec![Outbound {
                    bytes: err.into_bytes(),
                    addr: peer,
                }];
            }
        };

        // Send 202 Accepted to referrer
        let accepted = response_to(msg, 202, "Accepted");
        out.push(Outbound {
            bytes: accepted.into_bytes(),
            addr: peer,
        });

        // Create new INVITE to transfer target
        // We act as UAC for the new call leg
        let new_call_id = crate::message::new_branch(); // Use branch as call-id for simplicity
        let our_tag = format!("rustr{}", fastrand::u64(..));
        let uac_dialog = pbx_core::model::Dialog::new_uac(new_call_id.clone(), our_tag.clone(), 1);

        let new_leg_key = format!("{}:transfer", new_call_id);
        let from_user = leg.dialog.remote_tag.as_deref().unwrap_or("unknown");
        self.dialogs.insert(
            new_leg_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: target_ep.source,
                relay: None,
            },
        );

        // If attended transfer, create a subscription for NOTIFY messages
        let _sub_leg_key = if attended_transfer {
            let sub_call_id = format!("{}:refer", call_id);
            let sub_tag = format!("rustr{}", fastrand::u64(..));
            let subscription = pbx_core::model::Subscription {
                call_id: sub_call_id.clone(),
                local_tag: sub_tag.clone(),
                remote_tag: leg.dialog.local_tag.clone(),
                event: "refer".to_string(),
                state: pbx_core::model::SubscriptionState::Pending,
                expires: 3600,
                remote_contact: format!("<sip:{}@{}>", from_user, self.bind_addr),
            };
            self.registry.store_subscription(subscription);

            // Send initial NOTIFY (trying)
            out.extend(self.send_refer_notify(
                &sub_call_id,
                &sub_tag,
                &leg.dialog.local_tag,
                100,
                "Trying",
                peer,
            ));

            Some((sub_call_id, sub_tag))
        } else {
            None
        };

        // Build INVITE
        let mut invite = crate::message::SipMessage::new_request(
            crate::message::Method::Invite,
            &format!("sip:{}@{}", target_aor, self.bind_addr),
        );
        invite.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                crate::message::new_branch()
            ),
        );
        invite.push_header("Record-Route", &format!("<sip:{};lr>", self.bind_addr));
        invite.set_header("Max-Forwards", "70");
        invite.set_header(
            "From",
            &format!("<sip:{}@{};tag={}>", from_user, self.bind_addr, our_tag),
        );
        invite.set_header("To", &format!("<sip:{}@{}>", target_aor, self.bind_addr));
        invite.set_header("Call-ID", &new_call_id);
        invite.set_header("CSeq", "1 INVITE");
        invite.set_header(
            "Contact",
            &format!("<sip:{}@{}>", from_user, self.bind_addr),
        );
        invite.set_header("Refer-To", refer_to);
        invite.set_header(
            "Referred-By",
            &format!("<sip:{}@{}>", from_user, self.bind_addr),
        );
        // Copy SDP from original call if available
        if let Some(sdp) = &leg.dialog.remote_sdp {
            invite.set_header("Content-Type", "application/sdp");
            invite.body = sdp.as_bytes().to_vec();
        }

        out.push(Outbound {
            bytes: invite.into_bytes(),
            addr: target_ep.source,
        });

        // Update call state
        self.registry
            .set_call_state(call_id, pbx_core::model::CallState::Established);

        out
    }

    /// Send a NOTIFY for a refer subscription.
    fn send_refer_notify(
        &self,
        sub_call_id: &str,
        sub_local_tag: &str,
        sub_remote_tag: &str,
        status_code: u16,
        status_reason: &str,
        dest: SocketAddr,
    ) -> Vec<Outbound> {
        let mut notify = crate::message::SipMessage::new_request(
            crate::message::Method::Notify,
            &format!("sip:{}@{}", sub_remote_tag, self.bind_addr),
        );
        notify.push_header(
            "Via",
            &format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                crate::message::new_branch()
            ),
        );
        notify.set_header("Max-Forwards", "70");
        notify.set_header(
            "From",
            &format!(
                "<sip:{}@{};tag={}>",
                sub_remote_tag, self.bind_addr, sub_local_tag
            ),
        );
        notify.set_header(
            "To",
            &format!(
                "<sip:{}@{};tag={}>",
                sub_remote_tag, self.bind_addr, sub_remote_tag
            ),
        );
        notify.set_header("Call-ID", sub_call_id);
        notify.set_header("CSeq", "1 NOTIFY");
        notify.set_header("Event", "refer");
        notify.set_header("Subscription-State", "active;expires=3600");
        notify.set_header("Content-Type", "message/sipfrag");

        // Body is a SIP response fragment
        let body = format!(
            "SIP/2.0 {} {}
",
            status_code, status_reason
        );
        notify.body = body.into_bytes();
        notify.set_header("Content-Length", &notify.body.len().to_string());

        vec![Outbound {
            bytes: notify.into_bytes(),
            addr: dest,
        }]
    }

    /// Handle SIP INFO for DTMF (RFC 4733).
    /// Parses application/dtmf-relay body and emits DtmfReceived event.
    fn handle_info(
        &self,
        _leg: &mut CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
    ) -> Vec<Outbound> {
        let mut out = Vec::new();

        // Check Content-Type for application/dtmf-relay
        let content_type = msg.header("Content-Type").unwrap_or("");
        if !content_type
            .to_ascii_lowercase()
            .contains("application/dtmf-relay")
        {
            debug!(call_id = %call_id, content_type = %content_type, "INFO with unsupported content type");
            let err = response_to(msg, 415, "Unsupported Media Type");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        // Parse DTMF body (format: Signal=X\r\nDuration=Y\r\nVolume=Z\r\n)
        let body_str = String::from_utf8_lossy(&msg.body);
        let mut digit: Option<char> = None;
        let mut duration_ms: Option<u16> = None;
        let mut volume: Option<u8> = None;

        for line in body_str.lines() {
            let line = line.trim();
            if let Some((key, value)) = line.split_once('=') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "signal" => {
                        if let Ok(d) = value.trim().parse::<u8>() {
                            // DTMF signals: 0-9, 10=*, 11=#, 12=A, 13=B, 14=C, 15=D
                            digit = match d {
                                0..=9 => Some((b'0' + d) as char),
                                10 => Some('*'),
                                11 => Some('#'),
                                12 => Some('A'),
                                13 => Some('B'),
                                14 => Some('C'),
                                15 => Some('D'),
                                _ => None,
                            };
                        }
                    }
                    "duration" => {
                        if let Ok(d) = value.trim().parse::<u16>() {
                            duration_ms = Some(d);
                        }
                    }
                    "volume" => {
                        if let Ok(v) = value.trim().parse::<u8>() {
                            volume = Some(v);
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(d) = digit {
            // Emit DTMF event on the event bus
            let event = Event::DtmfReceived {
                call_id: call_id.to_string(),
                digit: d,
                duration_ms,
                volume,
            };
            self.registry.send_event(event);
            debug!(call_id = %call_id, digit = %d, duration = ?duration_ms, volume = ?volume, "DTMF received");
        } else {
            debug!(call_id = %call_id, "INFO with no valid Signal parameter");
        }

        // Respond with 200 OK
        let ok = response_to(msg, 200, "OK");
        out.push(Outbound {
            bytes: ok.into_bytes(),
            addr: peer,
        });

        // Forward INFO to the other leg
        let mut fwd = msg.clone();
        strip_top(&mut fwd, "Route");
        out.push(Outbound {
            bytes: fwd.into_bytes(),
            addr: _leg.remote_addr,
        });

        out
    }

    /// Handle UPDATE (RFC 4028) - session refresh.
    /// UPDATE allows updating session parameters (e.g., SDP) without changing dialog state.
    /// Typically used for session keepalive or media parameter changes.
    fn handle_update(
        &self,
        leg: &mut CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
    ) -> Vec<Outbound> {
        let mut out = Vec::new();

        // Check if dialog is established
        if leg.dialog.state != CallState::Established {
            debug!(call_id = %call_id, state = ?leg.dialog.state, "UPDATE received in non-established dialog");
            let err = response_to(msg, 481, "Call/Transaction Does Not Exist");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        // Check for SDP in body
        let has_sdp = msg
            .header("Content-Type")
            .map(|ct| ct.to_ascii_lowercase().contains("application/sdp"))
            .unwrap_or(false);

        if has_sdp {
            // Parse and validate SDP offer
            let body_str = String::from_utf8_lossy(&msg.body);
            if let Err(e) = pbx_media::validate_sdp(&body_str) {
                debug!(call_id = %call_id, error = %e, "Invalid SDP in UPDATE");
                let err = response_to(msg, 488, "Not Acceptable Here");
                return vec![Outbound {
                    bytes: err.into_bytes(),
                    addr: peer,
                }];
            }

            // Generate SDP answer (similar to re-INVITE)
            let hold_state = Self::detect_hold_state(&body_str);
            let answer_sdp = Self::generate_sdp_answer(&body_str, hold_state, &leg.dialog);
            leg.dialog.remote_sdp = Some(answer_sdp.clone());

            // Create 200 OK with SDP answer
            let mut ok = response_to(msg, 200, "OK");
            ok.set_header("Content-Type", "application/sdp");
            ok.body = answer_sdp.into_bytes();
            ok.set_header("Content-Length", &ok.body.len().to_string());
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward UPDATE to other leg with SDP
            let mut fwd = msg.clone();
            strip_top(&mut fwd, "Route");
            out.push(Outbound {
                bytes: fwd.into_bytes(),
                addr: leg.remote_addr,
            });
        } else {
            // UPDATE without SDP - just acknowledge session refresh
            let ok = response_to(msg, 200, "OK");
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward UPDATE to other leg
            let mut fwd = msg.clone();
            strip_top(&mut fwd, "Route");
            out.push(Outbound {
                bytes: fwd.into_bytes(),
                addr: leg.remote_addr,
            });
        }

        debug!(call_id = %call_id, has_sdp, "UPDATE handled");
        out
    }

    /// Handle PRACK (RFC 3262) - reliable provisional response acknowledgement.
    /// PRACK acknowledges a reliable provisional response (1xx with Require: 100rel).
    /// It can carry SDP for early media negotiation.
    fn handle_prack(
        &self,
        leg: &mut CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
    ) -> Vec<Outbound> {
        let mut out = Vec::new();

        // PRACK is only valid for early dialog state (before 2xx)
        if leg.dialog.state == CallState::Terminated {
            debug!(call_id = %call_id, "PRACK received for terminated dialog");
            let err = response_to(msg, 481, "Call/Transaction Does Not Exist");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        // Check for RSeq header (required for PRACK)
        let rseq = msg.header("RSeq").and_then(|v| v.parse::<u32>().ok());
        if rseq.is_none() {
            debug!(call_id = %call_id, "PRACK without RSeq header");
            let err = response_to(msg, 400, "Bad Request");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        }

        // Check for SDP in body
        let has_sdp = msg
            .header("Content-Type")
            .map(|ct| ct.to_ascii_lowercase().contains("application/sdp"))
            .unwrap_or(false);

        if has_sdp {
            // Parse and validate SDP
            let body_str = String::from_utf8_lossy(&msg.body);
            if let Err(e) = pbx_media::validate_sdp(&body_str) {
                debug!(call_id = %call_id, error = %e, "Invalid SDP in PRACK");
                let err = response_to(msg, 488, "Not Acceptable Here");
                return vec![Outbound {
                    bytes: err.into_bytes(),
                    addr: peer,
                }];
            }

            // Store remote SDP for early media
            leg.dialog.remote_sdp = Some(body_str.to_string());
        }

        // Respond with 200 OK
        let ok = response_to(msg, 200, "OK");
        out.push(Outbound {
            bytes: ok.into_bytes(),
            addr: peer,
        });

        // Forward PRACK to other leg
        let mut fwd = msg.clone();
        strip_top(&mut fwd, "Route");
        out.push(Outbound {
            bytes: fwd.into_bytes(),
            addr: leg.remote_addr,
        });

        debug!(call_id = %call_id, rseq = ?rseq, has_sdp, "PRACK handled");
        out
    }

    /// Detect hold state from SDP.
    /// Returns: None = normal, Some(true) = hold (sendonly/inactive), Some(false) = resume (sendrecv/recvonly)
    fn detect_hold_state(sdp: &str) -> Option<bool> {
        // Check media-level a= lines for sendonly, recvonly, inactive, sendrecv
        for line in sdp.lines() {
            let line = line.trim();
            if line.starts_with("a=sendonly") || line.starts_with("a=inactive") {
                return Some(true); // Hold
            } else if line.starts_with("a=sendrecv") || line.starts_with("a=recvonly") {
                return Some(false); // Resume (or receive only)
            }
        }
        // Also check session-level attributes
        for line in sdp.lines() {
            let line = line.trim();
            if line.starts_with("a=sendonly") || line.starts_with("a=inactive") {
                return Some(true);
            } else if line.starts_with("a=sendrecv") || line.starts_with("a=recvonly") {
                return Some(false);
            }
        }
        None
    }

    /// Generate SDP answer for re-INVITE.
    fn generate_sdp_answer(offer_sdp: &str, hold_state: Option<bool>, _dialog: &Dialog) -> String {
        let mut answer = String::new();
        let mut in_media = false;

        for line in offer_sdp.lines() {
            let line = line.trim();

            if line.starts_with("m=") {
                in_media = true;
                answer.push_str(line);
                answer.push('\n');
            } else if in_media && line.starts_with("a=") {
                // Replace or add direction attribute based on hold state
                if line.starts_with("a=sendonly")
                    || line.starts_with("a=recvonly")
                    || line.starts_with("a=sendrecv")
                    || line.starts_with("a=inactive")
                {
                    // Replace with our direction
                    let direction = match hold_state {
                        Some(true) => "a=recvonly",  // We receive only (they're on hold)
                        Some(false) => "a=sendrecv", // Normal two-way
                        None => "a=sendrecv",        // Default
                    };
                    answer.push_str(direction);
                    answer.push('\n');
                } else {
                    answer.push_str(line);
                    answer.push('\n');
                }
            } else if in_media && line.is_empty() {
                // End of media section
                in_media = false;
                answer.push_str(line);
                answer.push('\n');
            } else {
                answer.push_str(line);
                answer.push('\n');
            }
        }

        answer
    }

    fn reject(&self, msg: &SipMessage, peer: SocketAddr, code: u16, reason: &str) -> Vec<Outbound> {
        vec![Outbound {
            bytes: response_to(msg, code, reason).into_bytes(),
            addr: peer,
        }]
    }
}

fn strip_top(msg: &mut SipMessage, name: &str) {
    if let Some(idx) = msg
        .headers
        .iter()
        .position(|h| h.name.eq_ignore_ascii_case(name))
    {
        msg.headers.remove(idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{parameter, Method};

    fn parse(s: &str) -> SipMessage {
        parse_message(s.as_bytes()).expect("parse")
    }

    #[test]
    fn parses_register_request() {
        let raw = "REGISTER sip:server SIP/2.0\r\n\
                   Via: SIP/2.0/UDP 192.168.1.10:5060;branch=z9hG4bK1\r\n\
                   From: <sip:alice@server>;tag=abc\r\n\
                   To: <sip:alice@server>\r\n\
                   Call-ID: 123@192.168.1.10\r\n\
                   CSeq: 1 REGISTER\r\n\
                   Contact: <sip:alice@192.168.1.10:5060>\r\n\
                   Expires: 60\r\n\
                   Content-Length: 0\r\n\r\n";
        let msg = parse(raw);
        assert!(msg.is_request());
        assert_eq!(msg.method(), Some(&Method::Register));
        assert_eq!(msg.header("Expires"), Some("60"));
        assert_eq!(
            uri_user(msg.header("To").unwrap()).as_deref(),
            Some("alice")
        );
        assert_eq!(cseq_method(&msg), Some(Method::Register));
    }

    #[test]
    fn response_echoes_core_headers_and_adds_to_tag() {
        let req = parse(
            "INVITE sip:bob@server SIP/2.0\r\n\
             Via: SIP/2.0/UDP 10.0.0.1:5060;branch=z9hG4bKa\r\n\
             From: <sip:alice@server>;tag=t1\r\n\
             To: <sip:bob@server>\r\n\
             Call-ID: c1\r\n\
             CSeq: 1 INVITE\r\n\
             Content-Length: 0\r\n\r\n",
        );
        let resp = response_to(&req, 180, "Ringing");
        assert_eq!(resp.status_code(), Some(180));
        assert_eq!(resp.header("Call-ID"), Some("c1"));
        assert_eq!(resp.header("From"), Some("<sip:alice@server>;tag=t1"));
        assert!(parameter(resp.header("To").unwrap(), "tag").is_some());
    }

    #[test]
    fn serialize_roundtrips_content_length() {
        let mut msg = SipMessage::new_request(Method::Options, "sip:server");
        msg.set_header("Call-ID", "x");
        msg.body = b"hello".to_vec();
        let bytes = msg.into_bytes();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Content-Length: 5"));
        assert!(text.contains("Content-Type") == false);
        let reparsed = parse_message(&bytes).expect("reparse");
        assert_eq!(reparsed.body, b"hello");
    }

    #[test]
    fn dialog_uac_transitions() {
        let mut dialog = Dialog::new_uac("call1".to_string(), "tag1".to_string(), 1);
        assert_eq!(dialog.state, CallState::Trying);

        // 183 Session Progress
        assert_eq!(
            dialog.uac_transition(UacEvent::Provisional(183)).unwrap(),
            CallState::Proceeding
        );
        assert_eq!(dialog.state, CallState::Proceeding);

        // 180 Ringing
        assert_eq!(
            dialog.uac_transition(UacEvent::Provisional(180)).unwrap(),
            CallState::Ringing
        );
        assert_eq!(dialog.state, CallState::Ringing);

        // 200 OK
        assert_eq!(
            dialog.uac_transition(UacEvent::Success).unwrap(),
            CallState::Established
        );
        assert_eq!(dialog.state, CallState::Established);

        // BYE
        assert_eq!(
            dialog.uac_transition(UacEvent::ByeReceived).unwrap(),
            CallState::Terminated
        );
        assert_eq!(dialog.state, CallState::Terminated);
    }

    #[test]
    fn dialog_uas_transitions() {
        let mut dialog = Dialog::new_uas(
            "call1".to_string(),
            "tag1".to_string(),
            1,
            "tag2".to_string(),
        );
        assert_eq!(dialog.state, CallState::Trying);

        // Send 183
        assert_eq!(
            dialog
                .uas_transition(UasEvent::SendProvisional(183))
                .unwrap(),
            CallState::Proceeding
        );
        assert_eq!(dialog.state, CallState::Proceeding);

        // Send 180
        assert_eq!(
            dialog
                .uas_transition(UasEvent::SendProvisional(180))
                .unwrap(),
            CallState::Ringing
        );
        assert_eq!(dialog.state, CallState::Ringing);

        // Send 200
        assert_eq!(
            dialog.uas_transition(UasEvent::SendSuccess).unwrap(),
            CallState::Established
        );
        assert_eq!(dialog.state, CallState::Established);

        // Send BYE
        assert_eq!(
            dialog.uas_transition(UasEvent::ByeSent).unwrap(),
            CallState::Terminated
        );
        assert_eq!(dialog.state, CallState::Terminated);
    }
}
