//! RFC 3261 transaction layer (sans-I/O, UDP timers).
//!
//! Matches requests/responses by Via branch + sent-by + method, absorbs
//! duplicate requests/retransmissions, retransmits client requests and
//! non-2xx INVITE server responses, and reports timeout events.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use crate::handler::Outbound;
use crate::message::{cseq_method, parameter, parse_message, Method, SipMessage};

#[derive(Debug, Clone, Copy)]
pub struct TransactionConfig {
    pub t1: Duration,
    pub t2: Duration,
    pub t4: Duration,
    pub timer_d: Duration,
}

impl Default for TransactionConfig {
    fn default() -> Self {
        Self {
            t1: Duration::from_millis(500),
            t2: Duration::from_secs(4),
            t4: Duration::from_secs(5),
            timer_d: Duration::from_secs(32),
        }
    }
}

impl TransactionConfig {
    fn timer_b(&self) -> Duration {
        self.t1 * 64
    }

    fn timer_f(&self) -> Duration {
        self.t1 * 64
    }

    fn timer_h(&self) -> Duration {
        self.t1 * 64
    }

    fn timer_j(&self) -> Duration {
        self.t1 * 64
    }

    fn timer_k(&self) -> Duration {
        self.t4
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TxKey {
    branch: String,
    sent_by: String,
    method: String,
    peer: Option<SocketAddr>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedOut {
    pub branch: String,
    pub method: String,
    pub peer: SocketAddr,
    pub(crate) pending_invite: Option<ExpiredInvite>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExpiredInvite {
    pub(crate) call_id: String,
    pub(crate) from_tag: String,
}

fn expired_invite(request: &[u8]) -> Option<ExpiredInvite> {
    let invite = parse_message(request).ok()?;
    Some(ExpiredInvite {
        call_id: invite.header("Call-ID")?.to_owned(),
        from_tag: parameter(invite.header("From")?, "tag")?,
    })
}

#[derive(Debug, Default)]
pub struct Received {
    /// Raw request/response bytes to pass up to the transaction user.
    pub deliver: Option<Vec<u8>>,
    /// Cached responses or other datagrams that must be sent immediately.
    pub outbound: Vec<Outbound>,
}

#[derive(Debug, Default)]
pub struct TickResult {
    pub outbound: Vec<Outbound>,
    pub timed_out: Vec<TimedOut>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerState {
    Trying,
    Proceeding,
    Completed,
    Confirmed,
}

struct ServerTx {
    inviting: bool,
    state: ServerState,
    peer: SocketAddr,
    last_response: Option<(u16, Vec<u8>)>,
    final_status: Option<u16>,
    retransmit_next: Option<Instant>,
    retransmit_interval: Duration,
    deadline: Option<Instant>,
}

impl ServerTx {
    fn new(inviting: bool, peer: SocketAddr) -> Self {
        Self {
            inviting,
            state: ServerState::Trying,
            peer,
            last_response: None,
            final_status: None,
            retransmit_next: None,
            retransmit_interval: Duration::ZERO,
            deadline: None,
        }
    }

    fn record_response(
        &mut self,
        status: u16,
        bytes: Vec<u8>,
        now: Instant,
        cfg: TransactionConfig,
    ) {
        if self.final_status.is_some() {
            return;
        }
        self.last_response = Some((status, bytes));
        if status < 200 {
            self.state = ServerState::Proceeding;
            return;
        }
        self.final_status = Some(status);
        self.state = ServerState::Completed;
        if self.inviting {
            if status >= 300 {
                self.retransmit_interval = cfg.t1;
                self.retransmit_next = Some(now + cfg.t1);
            } else {
                self.retransmit_next = None;
            }
            self.deadline = Some(now + cfg.timer_h());
        } else {
            self.retransmit_next = None;
            self.deadline = Some(now + cfg.timer_j());
        }
    }

    fn on_ack(&mut self, now: Instant, cfg: TransactionConfig) {
        if !self.inviting {
            return;
        }
        if let Some(status) = self.final_status {
            if status >= 300 && self.state == ServerState::Completed {
                self.state = ServerState::Confirmed;
                self.retransmit_next = None;
                self.deadline = Some(now + cfg.t4);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClientState {
    Calling,
    Proceeding,
    Completed,
}

struct ClientTx {
    inviting: bool,
    peer: SocketAddr,
    request: Vec<u8>,
    state: ClientState,
    retransmit_next: Option<Instant>,
    retransmit_interval: Duration,
    deadline: Option<Instant>,
    final_status: Option<u16>,
}

impl ClientTx {
    fn new(
        inviting: bool,
        peer: SocketAddr,
        request: Vec<u8>,
        now: Instant,
        cfg: TransactionConfig,
    ) -> Self {
        Self {
            inviting,
            peer,
            request,
            state: ClientState::Calling,
            retransmit_next: Some(now + cfg.t1),
            retransmit_interval: cfg.t1,
            deadline: Some(
                now + if inviting {
                    cfg.timer_b()
                } else {
                    cfg.timer_f()
                },
            ),
            final_status: None,
        }
    }

    fn on_provisional(&mut self, now: Instant, cfg: TransactionConfig) {
        if self.final_status.is_some() {
            return;
        }
        self.state = ClientState::Proceeding;
        if self.inviting {
            self.retransmit_next = None;
        } else {
            self.retransmit_interval = cfg.t2;
            self.retransmit_next = Some(now + cfg.t2);
        }
    }

    fn on_final(&mut self, status: u16, now: Instant, cfg: TransactionConfig) -> bool {
        if self.final_status.is_some() {
            return false;
        }
        self.final_status = Some(status);
        self.state = ClientState::Completed;
        self.retransmit_next = None;
        if self.inviting && status < 300 {
            self.deadline = None;
            return true;
        }
        self.deadline = Some(
            now + if self.inviting {
                cfg.timer_d
            } else {
                cfg.timer_k()
            },
        );
        false
    }
}

pub struct TransactionLayer {
    config: TransactionConfig,
    pin_peer: bool,
    server: HashMap<TxKey, ServerTx>,
    client: HashMap<TxKey, ClientTx>,
}

impl Default for TransactionLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl TransactionLayer {
    pub fn new() -> Self {
        Self::with_config(TransactionConfig::default())
    }

    pub fn with_config(config: TransactionConfig) -> Self {
        Self {
            config,
            pin_peer: false,
            server: HashMap::new(),
            client: HashMap::new(),
        }
    }

    /// Scope cached responses, acknowledgements and client transactions to the
    /// actual UDP peer. Use only on listeners that require a stable source tuple.
    pub fn new_with_pinned_peers() -> Self {
        Self::with_config_and_pinned_peers(TransactionConfig::default())
    }

    pub fn with_config_and_pinned_peers(config: TransactionConfig) -> Self {
        Self {
            pin_peer: true,
            ..Self::with_config(config)
        }
    }

    pub fn transaction_count(&self) -> usize {
        self.server.len() + self.client.len()
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let mut next: Option<Instant> = None;
        for tx in self.server.values() {
            for candidate in [tx.retransmit_next, tx.deadline].into_iter().flatten() {
                next = Some(next.map_or(candidate, |current| current.min(candidate)));
            }
        }
        for tx in self.client.values() {
            for candidate in [tx.retransmit_next, tx.deadline].into_iter().flatten() {
                next = Some(next.map_or(candidate, |current| current.min(candidate)));
            }
        }
        next
    }

    /// Handle an inbound datagram. Duplicate requests/responses are absorbed
    /// (with cached retransmissions queued as needed).
    pub fn receive(&mut self, bytes: &[u8], peer: SocketAddr, now: Instant) -> Received {
        let Ok(msg) = parse_message(bytes) else {
            return Received::default();
        };
        if msg.is_request() {
            self.receive_request(&msg, bytes, peer, now)
        } else {
            self.receive_response(&msg, bytes, peer, now)
        }
    }

    fn receive_request(
        &mut self,
        msg: &SipMessage,
        bytes: &[u8],
        peer: SocketAddr,
        now: Instant,
    ) -> Received {
        let Some(method) = msg.method() else {
            return Received::default();
        };
        let Some((branch, sent_by)) = via_identity(msg) else {
            return Received {
                deliver: Some(bytes.to_vec()),
                outbound: Vec::new(),
            };
        };
        let key = TxKey {
            branch,
            sent_by,
            method: request_tx_method(method),
            peer: self.pin_peer.then_some(peer),
        };

        if *method == Method::Ack {
            if let Some(tx) = self.server.get_mut(&key) {
                tx.on_ack(now, self.config);
            }
            return Received {
                deliver: Some(bytes.to_vec()),
                outbound: Vec::new(),
            };
        }

        if let Some(tx) = self.server.get(&key) {
            let outbound = tx
                .last_response
                .as_ref()
                .map(|(_, resp)| Outbound {
                    bytes: resp.clone(),
                    addr: tx.peer,
                })
                .into_iter()
                .collect();
            return Received {
                deliver: None,
                outbound,
            };
        }

        let inviting = *method == Method::Invite;
        self.server.insert(key, ServerTx::new(inviting, peer));
        Received {
            deliver: Some(bytes.to_vec()),
            outbound: Vec::new(),
        }
    }

    fn receive_response(
        &mut self,
        msg: &SipMessage,
        bytes: &[u8],
        peer: SocketAddr,
        now: Instant,
    ) -> Received {
        let Some(status) = msg.status_code() else {
            return Received::default();
        };
        let Some((branch, sent_by)) = via_identity(msg) else {
            return Received::default();
        };
        let Some(cseq_method) = cseq_method(msg) else {
            return Received::default();
        };
        let key = TxKey {
            branch,
            sent_by,
            method: cseq_method.as_str().to_string(),
            peer: self.pin_peer.then_some(peer),
        };

        let (was_final, remove_now, outbound) = {
            let Some(tx) = self.client.get_mut(&key) else {
                return Received::default();
            };
            if status < 200 {
                tx.on_provisional(now, self.config);
                return Received {
                    deliver: Some(bytes.to_vec()),
                    outbound: Vec::new(),
                };
            }
            let was_final = tx.final_status.is_some();
            let remove_now = tx.on_final(status, now, self.config);
            let mut outbound = Vec::new();
            if tx.inviting && status >= 300 {
                if let Some(ack) = build_non_2xx_ack(&tx.request, msg) {
                    outbound.push(Outbound {
                        bytes: ack,
                        addr: tx.peer,
                    });
                }
            }
            (was_final, remove_now, outbound)
        };
        if remove_now {
            self.client.remove(&key);
        }
        Received {
            deliver: if was_final {
                None
            } else {
                Some(bytes.to_vec())
            },
            outbound,
        }
    }

    /// Register/manage outbound messages produced by the transaction user, then
    /// return the messages ready to write to the transport.
    pub fn send(&mut self, outbound: Vec<Outbound>, now: Instant) -> Vec<Outbound> {
        for item in &outbound {
            let Ok(msg) = parse_message(&item.bytes) else {
                continue;
            };
            let Some((branch, sent_by)) = via_identity(&msg) else {
                continue;
            };
            if msg.is_request() {
                let Some(method) = msg.method() else {
                    continue;
                };
                if *method == Method::Ack {
                    continue;
                }
                let key = TxKey {
                    branch,
                    sent_by,
                    method: request_tx_method(method),
                    peer: self.pin_peer.then_some(item.addr),
                };
                if !self.client.contains_key(&key) {
                    let inviting = *method == Method::Invite;
                    self.client.insert(
                        key,
                        ClientTx::new(inviting, item.addr, item.bytes.clone(), now, self.config),
                    );
                }
            } else {
                let Some(cseq) = cseq_method(&msg) else {
                    continue;
                };
                let key = TxKey {
                    branch,
                    sent_by,
                    method: cseq.as_str().to_string(),
                    peer: self.pin_peer.then_some(item.addr),
                };
                if let Some(status) = msg.status_code() {
                    if let Some(tx) = self.server.get_mut(&key) {
                        tx.record_response(status, item.bytes.clone(), now, self.config);
                    }
                }
            }
        }
        outbound
    }

    /// Advance all transaction timers to `now`.
    pub fn tick(&mut self, now: Instant) -> TickResult {
        let mut result = TickResult::default();
        let cfg = self.config;

        let server_keys: Vec<TxKey> = self.server.keys().cloned().collect();
        for key in server_keys {
            let mut remove = false;
            if let Some(tx) = self.server.get_mut(&key) {
                if let Some(deadline) = tx.deadline {
                    if now >= deadline {
                        if tx.state != ServerState::Confirmed {
                            result.timed_out.push(TimedOut {
                                branch: key.branch.clone(),
                                method: key.method.clone(),
                                peer: tx.peer,
                                pending_invite: None,
                            });
                        }
                        remove = true;
                    }
                }
                if !remove {
                    if let (Some(next), Some((_, response))) =
                        (tx.retransmit_next, tx.last_response.as_ref())
                    {
                        if now >= next {
                            result.outbound.push(Outbound {
                                bytes: response.clone(),
                                addr: tx.peer,
                            });
                            tx.retransmit_interval = tx.retransmit_interval.saturating_mul(2);
                            if tx.retransmit_interval > cfg.t2 {
                                tx.retransmit_interval = cfg.t2;
                            }
                            tx.retransmit_next = Some(now + tx.retransmit_interval);
                        }
                    }
                }
            }
            if remove {
                self.server.remove(&key);
            }
        }

        let client_keys: Vec<TxKey> = self.client.keys().cloned().collect();
        for key in client_keys {
            let mut remove = false;
            if let Some(tx) = self.client.get_mut(&key) {
                if let Some(deadline) = tx.deadline {
                    if now >= deadline {
                        result.timed_out.push(TimedOut {
                            branch: key.branch.clone(),
                            method: key.method.clone(),
                            peer: tx.peer,
                            pending_invite: if tx.inviting && tx.final_status.is_none() {
                                expired_invite(&tx.request)
                            } else {
                                None
                            },
                        });
                        remove = true;
                    }
                }
                if !remove {
                    if let Some(next) = tx.retransmit_next {
                        if now >= next {
                            result.outbound.push(Outbound {
                                bytes: tx.request.clone(),
                                addr: tx.peer,
                            });
                            tx.retransmit_interval = tx.retransmit_interval.saturating_mul(2);
                            if !tx.inviting && tx.retransmit_interval > cfg.t2 {
                                tx.retransmit_interval = cfg.t2;
                            }
                            tx.retransmit_next = Some(now + tx.retransmit_interval);
                        }
                    }
                }
            }
            if remove {
                self.client.remove(&key);
            }
        }

        result
    }
}

fn build_non_2xx_ack(request_bytes: &[u8], response: &SipMessage) -> Option<Vec<u8>> {
    let request = parse_message(request_bytes).ok()?;
    let request_uri = request.request_uri()?;
    let mut ack = SipMessage::new_request(Method::Ack, request_uri);
    for via in request.header_all("Via") {
        ack.add_header("Via", via);
    }
    ack.set_header(
        "Max-Forwards",
        request.header("Max-Forwards").unwrap_or("70"),
    );
    if let Some(from) = request.header("From") {
        ack.set_header("From", from);
    }
    if let Some(to) = response.header("To") {
        ack.set_header("To", to);
    }
    if let Some(call_id) = request.header("Call-ID") {
        ack.set_header("Call-ID", call_id);
    }
    let cseq_num = request.header("CSeq")?.split_whitespace().next()?;
    ack.set_header("CSeq", &format!("{cseq_num} ACK"));
    for route in request.header_all("Route") {
        ack.add_header("Route", route);
    }
    Some(ack.into_bytes())
}

fn request_tx_method(method: &Method) -> String {
    match method {
        Method::Ack => Method::Invite.as_str().to_string(),
        other => other.as_str().to_string(),
    }
}

fn via_identity(msg: &SipMessage) -> Option<(String, String)> {
    let via = msg.header("Via")?;
    let branch = parameter(via, "branch")?;
    let sent_by = via
        .split_whitespace()
        .nth(1)
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .to_string();
    Some((branch, sent_by))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{new_branch, Method, SipMessage};
    use std::net::SocketAddr;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn request(method: &str, branch: &str, call_id: &str, cseq: u32) -> Vec<u8> {
        let mut msg = SipMessage::new_request(
            method.parse::<Method>().expect("method"),
            "sip:bob@localhost",
        );
        msg.push_header(
            "Via",
            &format!("SIP/2.0/UDP 127.0.0.1:5100;branch={branch}"),
        );
        msg.set_header("From", "<sip:alice@localhost>;tag=t1");
        msg.set_header("To", "<sip:bob@localhost>");
        msg.set_header("Call-ID", call_id);
        msg.set_header("CSeq", &format!("{cseq} {method}"));
        msg.set_header("Contact", "<sip:alice@127.0.0.1:5100>");
        msg.into_bytes()
    }

    fn response(
        code: u16,
        reason: &str,
        branch: &str,
        call_id: &str,
        cseq_method: &str,
        cseq: u32,
    ) -> Vec<u8> {
        let mut msg = SipMessage::new_response(code, reason);
        msg.push_header(
            "Via",
            &format!("SIP/2.0/UDP 127.0.0.1:5100;branch={branch}"),
        );
        msg.set_header("From", "<sip:alice@localhost>;tag=t1");
        msg.set_header("To", "<sip:bob@localhost>;tag=t2");
        msg.set_header("Call-ID", call_id);
        msg.set_header("CSeq", &format!("{cseq} {cseq_method}"));
        msg.into_bytes()
    }

    fn parse(bytes: &[u8]) -> SipMessage {
        parse_message(bytes).expect("parse")
    }

    #[test]
    fn invite_client_retransmits_with_timer_a_and_stops_on_provisional() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let bytes = request("INVITE", &branch, "c1", 1);
        let out = vec![Outbound {
            bytes: bytes.clone(),
            addr: addr(5200),
        }];
        layer.send(out, t0);

        let tick1 = layer.tick(t0 + Duration::from_millis(500));
        assert_eq!(tick1.outbound.len(), 1);
        assert_eq!(tick1.outbound[0].addr, addr(5200));
        assert_eq!(tick1.outbound[0].bytes, bytes);

        let tick2 = layer.tick(t0 + Duration::from_millis(1500));
        assert_eq!(tick2.outbound.len(), 1);
        assert_eq!(
            parse(&tick2.outbound[0].bytes).method(),
            Some(&Method::Invite)
        );

        let prov = response(180, "Ringing", &branch, "c1", "INVITE", 1);
        let received = layer.receive(&prov, addr(5200), t0 + Duration::from_millis(1600));
        assert!(received.deliver.is_some());
        let tick3 = layer.tick(t0 + Duration::from_millis(5000));
        assert!(tick3.outbound.is_empty());

        let timeout = layer.tick(t0 + Duration::from_secs(32));
        assert_eq!(timeout.timed_out.len(), 1);
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn invite_client_timer_b_times_out_without_response() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        layer.send(
            vec![Outbound {
                bytes: request("INVITE", &branch, "c2", 1),
                addr: addr(5200),
            }],
            t0,
        );
        let result = layer.tick(t0 + Duration::from_secs(32));
        assert_eq!(result.timed_out.len(), 1);
        assert_eq!(result.timed_out[0].method, "INVITE");
        assert_eq!(
            result.timed_out[0].pending_invite.as_ref().unwrap().call_id,
            "c2"
        );
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn non_invite_client_timer_e_caps_at_t2() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        layer.send(
            vec![Outbound {
                bytes: request("OPTIONS", &branch, "c3", 1),
                addr: addr(5200),
            }],
            t0,
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(1500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(3500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(7500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(11500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(15500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(16000)).outbound.len(),
            0
        );
        let final_resp = response(200, "OK", &branch, "c3", "OPTIONS", 1);
        let received = layer.receive(&final_resp, addr(5200), t0 + Duration::from_millis(19000));
        assert!(received.deliver.is_some());
        let duplicate = layer.receive(&final_resp, addr(5200), t0 + Duration::from_millis(19500));
        assert!(duplicate.deliver.is_none());
        let timeout = layer.tick(t0 + Duration::from_millis(20000));
        assert!(timeout.outbound.is_empty());
        assert_eq!(layer.transaction_count(), 1);
        let timeout = layer.tick(t0 + Duration::from_millis(19500 + 5000));
        assert_eq!(timeout.timed_out.len(), 1);
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn server_non_invite_absorbs_duplicate_and_resends_cached_response() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let req = request("REGISTER", &branch, "c4", 1);
        let first = layer.receive(&req, addr(5100), t0);
        assert!(first.deliver.is_some());
        let ok = response(200, "OK", &branch, "c4", "REGISTER", 1);
        layer.send(
            vec![Outbound {
                bytes: ok.clone(),
                addr: addr(5100),
            }],
            t0,
        );

        let duplicate = layer.receive(&req, addr(5100), t0 + Duration::from_secs(1));
        assert!(duplicate.deliver.is_none());
        assert_eq!(duplicate.outbound.len(), 1);
        assert_eq!(duplicate.outbound[0].bytes, ok);

        let tick = layer.tick(t0 + Duration::from_secs(32));
        assert_eq!(tick.timed_out.len(), 1);
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn server_invite_non_2xx_retransmits_until_ack_then_timer_i() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let invite = request("INVITE", &branch, "c5", 1);
        assert!(layer.receive(&invite, addr(5100), t0).deliver.is_some());
        let busy = response(486, "Busy Here", &branch, "c5", "INVITE", 1);
        layer.send(
            vec![Outbound {
                bytes: busy.clone(),
                addr: addr(5100),
            }],
            t0,
        );

        assert_eq!(
            layer.tick(t0 + Duration::from_millis(500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(1500)).outbound.len(),
            1
        );
        assert_eq!(
            layer.tick(t0 + Duration::from_millis(2000)).outbound.len(),
            0
        );

        let ack_branch = branch.clone();
        let ack = request("ACK", &ack_branch, "c5", 1);
        let ack_received = layer.receive(&ack, addr(5100), t0 + Duration::from_millis(2500));
        assert!(ack_received.deliver.is_some());
        assert_eq!(layer.transaction_count(), 1);

        let confirmed = layer.tick(t0 + Duration::from_millis(2500 + 5000));
        assert_eq!(confirmed.outbound.len(), 0);
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn server_invite_non_2xx_timer_h_expires_without_ack() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let invite = request("INVITE", &branch, "c6", 1);
        layer.receive(&invite, addr(5100), t0);
        let busy = response(486, "Busy Here", &branch, "c6", "INVITE", 1);
        layer.send(
            vec![Outbound {
                bytes: busy.clone(),
                addr: addr(5100),
            }],
            t0,
        );
        let duplicate = layer.receive(&invite, addr(5100), t0 + Duration::from_secs(1));
        assert_eq!(duplicate.outbound.len(), 1);
        let expired = layer.tick(t0 + Duration::from_secs(32));
        assert_eq!(expired.timed_out.len(), 1);
        assert!(expired.timed_out[0].pending_invite.is_none());
        assert_eq!(layer.transaction_count(), 0);
    }

    #[test]
    fn duplicate_request_before_response_is_absorbed() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let invite = request("INVITE", &branch, "c7", 1);
        assert!(layer.receive(&invite, addr(5100), t0).deliver.is_some());
        let duplicate = layer.receive(&invite, addr(5100), t0 + Duration::from_secs(1));
        assert!(duplicate.deliver.is_none());
        assert!(duplicate.outbound.is_empty());
    }

    #[test]
    fn pinned_transactions_keep_identical_requests_from_different_peers_separate() {
        let mut layer = TransactionLayer::new_with_pinned_peers();
        let now = Instant::now();
        let branch = new_branch();
        let register = request("REGISTER", &branch, "same-register", 1);
        let ok = response(200, "OK", &branch, "same-register", "REGISTER", 1);
        let first = addr(5100);
        let other = addr(5200);
        assert!(layer.receive(&register, first, now).deliver.is_some());
        layer.send(
            vec![Outbound {
                bytes: ok.clone(),
                addr: first,
            }],
            now,
        );
        assert!(layer.receive(&register, other, now).deliver.is_some());
        assert!(layer.receive(&register, other, now).outbound.is_empty());
        let duplicate = layer.receive(&register, first, now);
        assert_eq!(duplicate.outbound[0].addr, first);
        assert_eq!(duplicate.outbound[0].bytes, ok);
    }

    #[test]
    fn pinned_transactions_ignore_responses_from_a_different_peer() {
        let mut layer = TransactionLayer::new_with_pinned_peers();
        let now = Instant::now();
        let branch = new_branch();
        let invite = request("INVITE", &branch, "pinned-call", 1);
        let expected = addr(5100);
        layer.send(
            vec![Outbound {
                bytes: invite,
                addr: expected,
            }],
            now,
        );
        let busy = response(486, "Busy Here", &branch, "pinned-call", "INVITE", 1);
        let foreign = layer.receive(&busy, addr(5200), now);
        assert!(foreign.deliver.is_none());
        assert!(foreign.outbound.is_empty());
        assert_eq!(layer.transaction_count(), 1);
        let correct = layer.receive(&busy, expected, now);
        assert_eq!(correct.deliver.as_deref(), Some(busy.as_slice()));
        assert_eq!(correct.outbound[0].addr, expected);
    }

    #[test]
    fn invite_client_non_2xx_final_sends_ack_and_absorbs_duplicate() {
        let mut layer = TransactionLayer::new();
        let t0 = Instant::now();
        let branch = new_branch();
        let invite = request("INVITE", &branch, "c8", 1);
        layer.send(
            vec![Outbound {
                bytes: invite.clone(),
                addr: addr(5100),
            }],
            t0,
        );

        let busy = response(486, "Busy Here", &branch, "c8", "INVITE", 1);
        let first = layer.receive(&busy, addr(5100), t0 + Duration::from_millis(100));
        assert!(first.deliver.is_some());
        assert_eq!(first.outbound.len(), 1);
        let ack = parse(&first.outbound[0].bytes);
        assert_eq!(ack.method(), Some(&Method::Ack));
        assert_eq!(ack.header("CSeq"), Some("1 ACK"));
        let ack_via = ack.header("Via").expect("ACK Via");
        assert!(ack_via.contains(&branch));
        let ack_to = ack.header("To").expect("ACK To");
        assert!(ack_to.contains("tag=t2"));
        assert_eq!(first.outbound[0].addr, addr(5100));

        let duplicate = layer.receive(&busy, addr(5100), t0 + Duration::from_millis(200));
        assert!(duplicate.deliver.is_none());
        assert_eq!(duplicate.outbound.len(), 1);
    }
}
