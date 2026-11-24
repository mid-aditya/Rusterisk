//! Request dispatcher and B2BUA-lite signaling bridge.
//!
//! Phase 1 scope: `REGISTER` (registrar), `OPTIONS`, and a two-leg signaling
//! relay between registered peers (`INVITE`/`ACK`/`BYE`/`CANCEL`). Media is
//! not touched here — that is Phase 2 (`pbx-media`).
//!
//! ponytail: routes next-hop by the `REGISTER` source address and keys dialogs
//! by Call-ID (no fork detection, single Via hop). Upgrade path: RFC 3263
//! next-hop resolution and full transaction/dialog state when multi-proxy
//! networks and NAT traversal are required.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::SystemTime;

use dashmap::DashMap;
use pbx_core::model::{CallSession, CallState, Endpoint, Transport};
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

#[derive(Clone)]
struct CallEntry {
    caller: SocketAddr,
    callee: SocketAddr,
    relay: Option<Arc<RtpRelay>>,
}

pub struct SipHandler {
    registry: Registry,
    calls: DashMap<String, CallEntry>,
    bind_addr: SocketAddr,
    media_bind_ip: IpAddr,
    advertise_ip: IpAddr,
}

impl SipHandler {
    pub fn new(registry: Registry, bind_addr: SocketAddr, media_bind_ip: IpAddr, advertise_ip: IpAddr) -> Self {
        Self { registry, calls: DashMap::new(), bind_addr, media_bind_ip, advertise_ip }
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
            && msg.status_code().is_some_and(|code| (200..300).contains(&code))
            && cseq_method(&msg) == Some(Method::Invite);
        if !is_offer && !is_answer {
            return out;
        }
        let Some((body, content_type)) = (|| {
            let content_type = msg.header("Content-Type")?;
            content_type.to_ascii_lowercase().starts_with("application/sdp").then_some((msg.body.clone(), content_type.to_string()))
        })() else {
            return out;
        };
        if body.is_empty() {
            return out;
        }

        let Some(rtp_peer) = pbx_media::sdp_audio_addr(&body) else {
            return out;
        };
        let Some((caller, callee, relay)) = self
            .calls
            .get(&call_id)
            .map(|entry| (entry.caller, entry.callee, entry.relay.clone()))
        else {
            return out;
        };

        let relay = if let Some(relay) = relay {
            relay
        } else if is_offer {
            match RtpRelay::bind(self.media_bind_ip).await {
                Ok(relay) => {
                    let relay = Arc::new(relay);
                    if let Some(mut entry) = self.calls.get_mut(&call_id) {
                        entry.relay = Some(relay.clone());
                    } else {
                        return out;
                    }
                    relay
                }
                Err(error) => {
                    warn!(%error, %call_id, "failed to bind RTP relay");
                    out.retain(|packet| packet.addr != callee);
                    return out;
                }
            }
        } else {
            return out;
        };

        let relay_addr = if is_offer {
            relay.caller_addr(self.advertise_ip)
        } else {
            relay.callee_addr(self.advertise_ip)
        };
        let Ok(relay_addr) = relay_addr else { return out; };
        let Some(rewritten) = rewrite_sdp(&body, self.advertise_ip, relay_addr) else { return out; };
        relay.set_peer(is_offer, rtp_peer);
        msg.body = rewritten;
        msg.set_header("Content-Type", &content_type);
        msg.set_header("Content-Length", &msg.body.len().to_string());
        let packet = msg.into_bytes();
        let dest = if is_offer { callee } else { caller };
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
            return self.handle_in_dialog(&msg, peer);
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
                vec![Outbound { bytes: resp.into_bytes(), addr: peer }]
            }
            Method::Invite => self.handle_invite(&msg, peer),
            Method::Ack | Method::Bye | Method::Cancel => self.handle_in_dialog(&msg, peer),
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
                registered_at: SystemTime::now(),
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

        vec![Outbound { bytes: resp.into_bytes(), addr: peer }]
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

        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let session = CallSession::new(call_id.to_string(), from_aor, target.clone());
        self.registry.create_call(session);
        self.registry.set_call_state(call_id.to_string(), CallState::Trying);

        self.calls.insert(call_id.to_string(), CallEntry { caller: peer, callee: callee.source, relay: None });

        // Establish our hop: prepend Via + Record-Route, then forward downstream.
        let mut fwd = msg.clone();
        fwd.push_header(
            "Via",
            &format!("SIP/2.0/UDP {};branch={};rport", self.bind_addr, new_branch()),
        );
        fwd.push_header("Record-Route", &format!("<sip:{};lr>", self.bind_addr));
        fwd.set_header("Max-Forwards", "70");

        let trying = response_to(msg, 100, "Trying");
        debug!(
            call_id = %call_id,
            from = %peer,
            to = %callee.source,
            "invite routed"
        );

        vec![
            Outbound { bytes: fwd.into_bytes(), addr: callee.source },
            Outbound { bytes: trying.into_bytes(), addr: peer },
        ]
    }

    fn handle_in_dialog(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
        let Some(call_id) = msg.header("Call-ID") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };

        let Some((caller, callee)) = self.calls.get(call_id).map(|e| (e.caller, e.callee)) else {
            // Never answer a response; just drop unmatched responses/ACKs.
            if !msg.is_request() || msg.method() == Some(&Method::Ack) {
                trace!(call_id = %call_id, "unmatched in-dialog message; ignoring");
                return Vec::new();
            }
            return self.reject(msg, peer, 481, "Call/Transaction Does Not Exist");
        };

        let dest = if peer == caller {
            callee
        } else if peer == callee {
            caller
        } else {
            trace!(call_id = %call_id, peer = %peer, "message from unknown party; dropping");
            return Vec::new();
        };

        let is_response = !msg.is_request();
        let mut fwd = msg.clone();

        if !is_response {
            // Strip our Record-Route hop before forwarding mid-dialog requests.
            strip_top(&mut fwd, "Route");
        } else if peer == callee {
            // Response to the INVITE we forwarded upstream: strip our Via.
            strip_top(&mut fwd, "Via");
        }

        let mut out = vec![Outbound { bytes: fwd.into_bytes(), addr: dest }];

        if !is_response && msg.method() == Some(&Method::Cancel) {
            self.calls.remove(call_id);
            out.push(Outbound { bytes: response_to(msg, 200, "OK").into_bytes(), addr: peer });
        }

        // Tear down the transaction once BYE is acknowledged by the far side.
        if is_response
            && msg.status_code().map_or(false, |c| c >= 200)
            && cseq_method(msg) == Some(Method::Bye)
        {
            self.calls.remove(call_id);
            self.registry.set_call_state(call_id.to_string(), CallState::Terminated);
            debug!(call_id = %call_id, "call terminated");
        }

        out
    }

    fn reject(&self, msg: &SipMessage, peer: SocketAddr, code: u16, reason: &str) -> Vec<Outbound> {
        vec![Outbound { bytes: response_to(msg, code, reason).into_bytes(), addr: peer }]
    }
}

fn strip_top(msg: &mut SipMessage, name: &str) {
    if let Some(idx) = msg.headers.iter().position(|h| h.name.eq_ignore_ascii_case(name)) {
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
        assert_eq!(uri_user(msg.header("To").unwrap()).as_deref(), Some("alice"));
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
}
