//! Request dispatcher and B2BUA signaling bridge with RFC 3261 dialog state machine.
//!
//! This module implements a Back-to-Back User Agent (B2BUA) that maintains
//! separate dialogs for each call leg (caller and callee) with proper state
//! transitions per RFC 3261.

use std::collections::{HashMap, VecDeque};

use pbx_acd::wholesale_routing::HeaderEdit;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use dashmap::DashMap;
use fastrand;
use pbx_acd::{AcEngine, AgentId, AgentState, DialogRecord, QueueId, QueuedCall};
use pbx_ai_bridge::{AiBridge, SessionEvent, SessionId};
use pbx_core::accounts::EndpointStore;
use pbx_core::events::Event;
use pbx_core::model::{
    CallSession, CallState, ContactBinding, Dialog, DialogRole, Transport, UacEvent, UasEvent,
};
use pbx_core::registry::Registry;
use pbx_core::Trunk;
use pbx_dialplan::{CallFlow, Dialplan, DialplanAction, DialplanEngine};
use pbx_license::{LicenseBlock, LicenseManager};
use pbx_media::codec::PayloadCodec;
use pbx_media::playback::{AudioClip, Playlist};
use pbx_media::recording::{Direction, RecordingMode};
use pbx_media::sdp::{CodecFormat, SdpSession};
use pbx_media::srtp::CryptoAttribute;
use pbx_media::{CaptureManager, PlaybackHandle, RtpRelay};
use tokio::sync::mpsc;
use tracing::{debug, trace, warn};
use uuid::Uuid;

use crate::digest;
use crate::drain::DrainController;
use crate::ivr::{IvrStore, PreparedMenu};
use crate::message::{
    cseq_method, new_branch, parameter, parse_message, response_to, uri_user, Method, SipMessage,
    StartLine, DEFAULT_EXPIRES,
};
use crate::negotiation::{self, StreamPlan};
use crate::router::{RouteWebhookRequest, RouteWebhookResponse, WebhookRouter};
use crate::security::{RequestDecision, SecurityEvent, SecurityPolicy};
use crate::transaction::TimedOut;
use crate::trunk::{TrunkLimitError, TrunkLimits};

mod carrier_breaker;
mod carrier_metrics;
mod control;
mod tenant_admission;
mod voicemail;
pub use carrier_breaker::CarrierBreakerConfig;
use carrier_metrics::CarrierAccounting;
pub use carrier_metrics::{AnsweredCarrierRate, CarrierMetrics};
pub use control::{CallControlError, OriginateOutcome};
use tenant_admission::TenantAdmission;
pub use tenant_admission::TenantLimits;

const NONCE_LIFETIME: Duration = Duration::from_secs(300);

struct NonceEntry {
    issued_at: Instant,
    last_nc: HashMap<String, u32>,
}

enum AuthOutcome {
    Accepted,
    Stale,
    Rejected,
}

#[derive(Clone)]
struct PendingTrunkRoute {
    trunk: Trunk,
    targets: Vec<SocketAddr>,
    original_invite: SipMessage,
    wholesale: VecDeque<WholesaleHop>,
}

pub(crate) enum WholesaleAdmission<'a> {
    Ungated,
    Check(&'a mut bool),
    Reserved(Uuid),
}

/// A carrier selected from a tenant's configured egress targets.
#[derive(Clone)]
pub(crate) struct WholesaleHop {
    pub(crate) carrier: String,
    pub(crate) target: SocketAddr,
    pub(crate) number: String,
    pub(crate) headers: Vec<HeaderEdit>,
    pub(crate) rate_currency: String,
    pub(crate) rate_micros_per_minute: u64,
}

impl WholesaleHop {
    fn trunk(&self) -> Trunk {
        Trunk::new(&self.carrier, &self.carrier).with_target(self.target)
    }

    fn edit(&self, msg: &mut SipMessage) {
        msg.headers.retain(|header| {
            !header
                .name
                .to_ascii_lowercase()
                .starts_with("x-rusterisk-route-")
        });
        for edit in &self.headers {
            if let HeaderEdit::Set { name, value } = edit {
                msg.set_header(name, value);
            }
        }
    }
}

/// A datagram to emit in response to a handled message.
#[derive(Debug, Clone)]
pub struct Outbound {
    pub bytes: Vec<u8>,
    pub addr: SocketAddr,
}

/// Options that control how the SIP handler applies the dialplan.
#[derive(Debug, Clone)]
pub struct DialplanOptions {
    pub default_context: String,
    pub sound_dir: Option<PathBuf>,
    pub recordings_dir: Option<PathBuf>,
}

impl Default for DialplanOptions {
    fn default() -> Self {
        Self {
            default_context: "default".to_string(),
            sound_dir: None,
            recordings_dir: None,
        }
    }
}

/// Routing decision produced by running the dialplan for an INVITE.
enum DialplanRoute {
    Direct,
    Dial {
        destination: String,
        record: Option<String>,
    },
    Queue {
        queue: String,
        record: Option<String>,
    },
    Local {
        playback: Vec<String>,
        record: Option<String>,
    },
    Voicemail {
        mailbox: String,
    },
    Ai {
        greeting: Option<String>,
        listen: bool,
        language: Option<String>,
        voice: Option<String>,
        transfer: Option<String>,
        transfer_on: Option<String>,
        record: Option<String>,
    },
    Reject {
        code: u16,
        reason: String,
    },
}

#[derive(Clone)]
struct QueueLegInfo {
    queue_id: QueueId,
    queued_call_id: Uuid,
    agent_id: AgentId,
}

#[derive(Clone)]
struct AiInvocation {
    greeting: Option<String>,
    listen: bool,
    language: Option<String>,
    voice: Option<String>,
    transfer: Option<String>,
    transfer_on: Option<String>,
}

#[derive(Clone)]
pub(super) struct TransferContext {
    pub(super) dialogs: Arc<DashMap<String, CallLeg>>,
    pub(super) registry: Registry,
    pub(super) bind_addr: SocketAddr,
    pub(super) advertise_ip: IpAddr,
    pub(super) outbound_tx: Option<mpsc::UnboundedSender<Outbound>>,
}

enum WebhookPrecheck {
    NotApplicable,
    Denied(Vec<Outbound>),
    Proceed {
        call_id: String,
        route: Option<DialplanRoute>,
    },
}

fn pcm_bytes_to_i16(data: &[u8]) -> Vec<i16> {
    data.chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect()
}

fn default_reason(code: u16) -> &'static str {
    match code {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        480 => "Temporarily Unavailable",
        486 => "Busy Here",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

fn webhook_hangup_route(
    code: Option<u16>,
    reason: Option<String>,
    cause: Option<u16>,
) -> DialplanRoute {
    if let Some(code) = code.filter(|code| (300..700).contains(code)) {
        let reason = reason
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| default_reason(code).to_string());
        return DialplanRoute::Reject { code, reason };
    }
    let (code, reason) = match cause {
        Some(17) => (486, "Busy Here"),
        Some(18) | Some(19) => (480, "Temporarily Unavailable"),
        Some(21) => (403, "Forbidden"),
        _ => (404, "Not Found"),
    };
    DialplanRoute::Reject {
        code,
        reason: reason.to_string(),
    }
}

fn webhook_response_route(response: RouteWebhookResponse) -> Option<DialplanRoute> {
    match response {
        RouteWebhookResponse::Dial {
            destination,
            record,
        } => {
            if destination.trim().is_empty() {
                None
            } else {
                Some(DialplanRoute::Dial {
                    destination,
                    record,
                })
            }
        }
        RouteWebhookResponse::Playback { files, record } => Some(DialplanRoute::Local {
            playback: files,
            record,
        }),
        RouteWebhookResponse::Hangup {
            code,
            reason,
            cause,
        } => Some(webhook_hangup_route(code, reason, cause)),
        RouteWebhookResponse::Dialplan | RouteWebhookResponse::Continue => None,
    }
}

fn classify_flow(flow: &CallFlow) -> DialplanRoute {
    let record = flow.actions.iter().find_map(|action| match action {
        DialplanAction::Record { file } => Some(file.clone()),
        _ => None,
    });
    if let Some((greeting, listen, language, voice, transfer, transfer_on)) =
        flow.actions.iter().find_map(|action| match action {
            DialplanAction::Ai {
                greeting,
                listen,
                language,
                voice,
                transfer,
                transfer_on,
            } => Some((
                greeting.clone(),
                *listen,
                language.clone(),
                voice.clone(),
                transfer.clone(),
                transfer_on.clone(),
            )),
            _ => None,
        })
    {
        return DialplanRoute::Ai {
            greeting,
            listen,
            language,
            voice,
            transfer,
            transfer_on,
            record,
        };
    }
    if let Some((technology, destination)) = flow.actions.iter().find_map(|action| match action {
        DialplanAction::Dial {
            technology,
            destination,
            ..
        } => Some((technology.clone(), destination.clone())),
        _ => None,
    }) {
        if destination.is_empty() {
            return DialplanRoute::Reject {
                code: 404,
                reason: "Not Found".to_string(),
            };
        }
        let technology = technology.to_ascii_uppercase();
        if technology != "SIP" && technology != "PJSIP" {
            return DialplanRoute::Reject {
                code: 503,
                reason: "Service Unavailable".to_string(),
            };
        }
        return DialplanRoute::Dial {
            destination,
            record,
        };
    }
    let playback: Vec<String> = flow
        .actions
        .iter()
        .filter_map(|action| match action {
            DialplanAction::Playback { file, .. } => Some(
                file.split('&')
                    .filter(|item| !item.is_empty())
                    .map(str::to_string),
            ),
            _ => None,
        })
        .flatten()
        .collect();
    if !playback.is_empty() {
        return DialplanRoute::Local { playback, record };
    }
    if let Some(mailbox) = flow.actions.iter().find_map(|action| match action {
        DialplanAction::Voicemail { mailbox } => Some(mailbox.clone()),
        _ => None,
    }) {
        return DialplanRoute::Voicemail { mailbox };
    }
    if let Some(cause) = flow.actions.iter().find_map(|action| match action {
        DialplanAction::Hangup { cause } => Some(*cause),
        _ => None,
    }) {
        let (code, reason) = match cause {
            Some(17) => (486, "Busy Here"),
            Some(18) | Some(19) => (480, "Temporarily Unavailable"),
            Some(21) => (403, "Forbidden"),
            _ => (404, "Not Found"),
        };
        return DialplanRoute::Reject {
            code,
            reason: reason.to_string(),
        };
    }
    if flow
        .actions
        .iter()
        .any(|action| matches!(action, DialplanAction::Answer))
    {
        return DialplanRoute::Local {
            playback: Vec::new(),
            record,
        };
    }
    if let Some(queue) = flow.actions.iter().find_map(|action| match action {
        DialplanAction::Queue { queue } => Some(queue.clone()),
        _ => None,
    }) {
        return DialplanRoute::Queue { queue, record };
    }
    DialplanRoute::Reject {
        code: 404,
        reason: "Not Found".to_string(),
    }
}

fn caller_display_name(msg: &SipMessage) -> String {
    let Some(from) = msg.header("From") else {
        return String::new();
    };
    match from.find('<') {
        Some(idx) => from[..idx].trim().trim_matches('"').to_string(),
        None => String::new(),
    }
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
    /// Key of the opposite leg in `dialogs`
    peer_key: String,
    /// Forwarded INVITE for UAC legs, used to build branch CANCEL on fork loss
    invite_request: Option<SipMessage>,
    /// Per-stream codec negotiation plan (empty when no endpoint preference applies)
    codecs: Vec<StreamPlan>,
    /// Dialplan `Dial(...)` destination used for this leg
    route_target: Option<String>,
    /// Playback files for a locally answered IVR call
    local_playback: Option<Vec<String>>,
    local_ivr: Option<LocalIvr>,
    /// Dialplan `Record(...)` destination for this call
    record_file: Option<String>,
    /// Queue/agent assignment for calls routed through the ACD
    queue: Option<QueueLegInfo>,
    /// Dialplan `AI(...)` invocation for a locally answered AI call
    local_ai: Option<AiInvocation>,
    /// AI bridge session bound to this leg (ended when the leg tears down)
    ai_session: Option<SessionId>,
    /// This UAC leg is a server-side transfer target for an AI-answered call
    transfer_pending: bool,
    /// Active playback tasks (stopped when the leg is torn down)
    playback_handles: Arc<Mutex<Vec<PlaybackHandle>>>,
}

#[derive(Clone)]
struct LocalIvr {
    menu: Arc<PreparedMenu>,
    payload: Option<PayloadCodec>,
}

/// Dialog key: Call-ID + local tag (our tag for this leg)
fn dialog_key(call_id: &str, local_tag: &str) -> String {
    format!("{};{}", call_id, local_tag)
}

fn new_local_tag() -> String {
    format!("rustr{}", fastrand::u64(..))
}

/// Replace the `tag=` parameter in a From/To header value, appending it if absent.
fn replace_tag(header: &str, new_tag: &str) -> String {
    let lower = header.to_ascii_lowercase();
    if let Some(idx) = lower.find(";tag=") {
        let prefix = &header[..idx];
        let after = &header[idx + 5..];
        let suffix = after.find(';').map(|semi| &after[semi..]).unwrap_or("");
        format!("{prefix};tag={new_tag}{suffix}")
    } else {
        format!("{header};tag={new_tag}")
    }
}

/// Build a response whose `To` tag is our local dialog tag.
fn dialog_response(req: &SipMessage, code: u16, reason: &str, local_tag: &str) -> SipMessage {
    let mut resp = response_to(req, code, reason);
    if let Some(to) = req.header("To") {
        resp.set_header("To", &replace_tag(to, local_tag));
    }
    resp
}

fn b2bua_contact(bind_addr: SocketAddr) -> String {
    format!("<sip:rusterisk@{bind_addr}>")
}

fn sent_by_host(sent_by: &str) -> &str {
    if let Some(rest) = sent_by.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else if sent_by.matches(':').count() == 1 {
        sent_by.split(':').next().unwrap_or(sent_by)
    } else {
        sent_by
    }
}

fn apply_via_nat(via: &str, peer: SocketAddr) -> String {
    let trimmed = via.trim();
    let mut segments = trimmed.split(';');
    let Some(sent_part) = segments.next().map(str::trim) else {
        return via.to_string();
    };
    let Some(sent_by) = sent_part.split_whitespace().nth(1) else {
        return via.to_string();
    };
    let host = sent_by_host(sent_by);
    let ip_differs = host.parse::<IpAddr>().ok() != Some(peer.ip());
    let params: Vec<&str> = segments.collect();
    let has_rport = params.iter().any(|param| {
        param
            .trim()
            .split('=')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("rport")
    });
    if !has_rport && !ip_differs {
        return via.to_string();
    }
    let mut updated = Vec::new();
    let mut has_received = false;
    for param in params {
        let param = param.trim();
        if param.is_empty() {
            continue;
        }
        let key = param.split('=').next().unwrap_or("").trim();
        if key.eq_ignore_ascii_case("rport") {
            updated.push(format!("rport={}", peer.port()));
        } else if key.eq_ignore_ascii_case("received") {
            updated.push(format!("received={}", peer.ip()));
            has_received = true;
        } else {
            updated.push(param.to_string());
        }
    }
    if !has_received {
        updated.push(format!("received={}", peer.ip()));
    }
    format!("{};{}", sent_part, updated.join(";"))
}

fn apply_nat_to_responses(out: Vec<Outbound>) -> Vec<Outbound> {
    out.into_iter()
        .map(|mut item| {
            if let Ok(mut msg) = parse_message(&item.bytes) {
                if !msg.is_request() {
                    if let Some(via) = msg
                        .headers
                        .iter_mut()
                        .find(|header| header.name.eq_ignore_ascii_case("Via"))
                    {
                        let updated = apply_via_nat(&via.value, item.addr);
                        if updated != via.value {
                            via.value = updated;
                            item.bytes = msg.into_bytes();
                        }
                    }
                }
            }
            item
        })
        .collect()
}

fn host_for_uri(host: IpAddr) -> String {
    match host {
        IpAddr::V4(_) => host.to_string(),
        IpAddr::V6(_) => format!("[{host}]"),
    }
}

fn sip_uri_for_target(user: &str, target: SocketAddr) -> String {
    let host = host_for_uri(target.ip());
    if target.port() == 5060 {
        format!("sip:{user}@{host}")
    } else {
        format!("sip:{user}@{host}:{}", target.port())
    }
}

fn format_caller_id(value: &str, host: IpAddr) -> String {
    let trimmed = value.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.contains('<') {
        trimmed.to_string()
    } else if lower.starts_with("sip:") || lower.starts_with("sips:") {
        format!("<{trimmed}>")
    } else {
        format!("<sip:{trimmed}@{}>", host_for_uri(host))
    }
}

fn max_forwards(msg: &SipMessage) -> u32 {
    msg.header("Max-Forwards")
        .and_then(|value| value.trim().parse::<u32>().ok())
        .unwrap_or(70)
}

fn decremented_max_forwards(msg: &SipMessage) -> String {
    max_forwards(msg).saturating_sub(1).to_string()
}

fn build_cancel_from_invite(invite: &SipMessage) -> Option<Vec<u8>> {
    let request_uri = invite.request_uri()?;
    let mut cancel = SipMessage::new_request(Method::Cancel, request_uri);
    for header in &invite.headers {
        match header.name.to_ascii_lowercase().as_str() {
            "content-type" | "content-length" | "contact" | "record-route" => {}
            "cseq" => {
                let num = header.value.split_whitespace().next()?;
                cancel.add_header("CSeq", &format!("{num} CANCEL"));
            }
            _ => cancel.add_header(&header.name, &header.value),
        }
    }
    cancel.set_header("Max-Forwards", "70");
    Some(cancel.into_bytes())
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
    dialogs: Arc<DashMap<String, CallLeg>>,
    accounts: Option<EndpointStore>,
    require_account_auth: bool,
    security: Option<SecurityPolicy>,
    dialplan: Option<Dialplan>,
    ivr: Option<Arc<IvrStore>>,
    voicemail: Option<Arc<pbx_voicemail::VoicemailStore>>,
    tenant_mailboxes: std::collections::HashSet<String>,
    voicemail_sessions: DashMap<String, voicemail::VoicemailSession>,
    mwi_subscriptions: DashMap<String, voicemail::MwiSubscription>,
    voicemail_max_secs: u64,
    notify_cseq: std::sync::atomic::AtomicU32,
    dialplan_options: DialplanOptions,
    acd: Option<Arc<AcEngine>>,
    webhook_router: Option<WebhookRouter>,
    pending_routes: DashMap<String, DialplanRoute>,
    pending_control: DashMap<String, control::PendingControl>,
    nonces: DashMap<String, NonceEntry>,
    trunk_limits: TrunkLimits,
    trunk_routes: DashMap<String, PendingTrunkRoute>,
    carrier_accounting: Option<Mutex<CarrierAccounting>>,
    bind_addr: SocketAddr,
    media_bind_ip: IpAddr,
    advertise_ip: IpAddr,
    ai_bridge: Option<Arc<AiBridge>>,
    ai_default_greeting: Option<String>,
    ai_default_listen: bool,
    outbound_tx: Option<mpsc::UnboundedSender<Outbound>>,
    capture: Option<Arc<CaptureManager>>,
    drain: DrainController,
    license: Option<Arc<LicenseManager>>,
    shared_admission: Option<Arc<SharedCallAdmission>>,
    tenant_admission: Option<Mutex<TenantAdmission>>,
}

type CallScopes = Vec<Weak<DashMap<String, CallLeg>>>;

/// Serializes call admission across the handlers of one licensed process.
#[derive(Default)]
pub struct SharedCallAdmission {
    scopes: Mutex<CallScopes>,
}

fn count_active_dialogs(dialogs: &DashMap<String, CallLeg>) -> usize {
    dialogs
        .iter()
        .map(|entry| entry.value().dialog.call_id.clone())
        .collect::<std::collections::HashSet<_>>()
        .len()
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
            dialogs: Arc::new(DashMap::new()),
            accounts: None,
            require_account_auth: false,
            security: None,
            dialplan: None,
            ivr: None,
            voicemail: None,
            tenant_mailboxes: std::collections::HashSet::new(),
            voicemail_sessions: DashMap::new(),
            mwi_subscriptions: DashMap::new(),
            voicemail_max_secs: 180,
            notify_cseq: std::sync::atomic::AtomicU32::new(0),
            dialplan_options: DialplanOptions::default(),
            acd: None,
            webhook_router: None,
            pending_routes: DashMap::new(),
            pending_control: DashMap::new(),
            nonces: DashMap::new(),
            trunk_limits: TrunkLimits::new(),
            trunk_routes: DashMap::new(),
            carrier_accounting: None,
            bind_addr,
            media_bind_ip,
            advertise_ip,
            ai_bridge: None,
            ai_default_greeting: None,
            ai_default_listen: true,
            outbound_tx: None,
            capture: None,
            drain: DrainController::new(),
            license: None,
            shared_admission: None,
            tenant_admission: None,
        }
    }

    pub fn with_license(mut self, license: Arc<LicenseManager>) -> Self {
        self.license = Some(license);
        self
    }

    pub fn with_shared_call_admission(mut self, admission: Arc<SharedCallAdmission>) -> Self {
        let scope = Arc::downgrade(&self.dialogs);
        {
            let mut scopes = admission.scopes.lock().expect("call admission lock");
            scopes.retain(|existing| existing.strong_count() > 0);
            if !scopes.iter().any(|existing| existing.ptr_eq(&scope)) {
                scopes.push(scope);
            }
        }
        self.shared_admission = Some(admission);
        self
    }

    fn lock_admission(&self) -> Option<MutexGuard<'_, CallScopes>> {
        self.shared_admission
            .as_ref()
            .map(|shared| shared.scopes.lock().expect("call admission lock"))
    }

    fn admission_active_calls(&self, scopes: Option<&[Weak<DashMap<String, CallLeg>>]>) -> usize {
        scopes.map_or_else(
            || self.active_calls(),
            |scopes| {
                scopes
                    .iter()
                    .filter_map(Weak::upgrade)
                    .map(|dialogs| count_active_dialogs(&dialogs))
                    .sum()
            },
        )
    }

    pub fn with_drain(mut self, drain: DrainController) -> Self {
        self.drain = drain;
        self
    }

    pub fn drain_controller(&self) -> DrainController {
        self.drain.clone()
    }

    pub fn begin_drain(&self) {
        self.drain.trigger();
    }

    pub fn is_draining(&self) -> bool {
        self.drain.is_draining()
    }

    /// Number of distinct calls that still have dialog legs in the handler.
    pub fn active_calls(&self) -> usize {
        count_active_dialogs(&self.dialogs)
    }

    pub fn with_outbound_tx(mut self, tx: mpsc::UnboundedSender<Outbound>) -> Self {
        self.outbound_tx = Some(tx);
        self
    }

    pub fn with_capture(mut self, capture: Arc<CaptureManager>) -> Self {
        self.capture = Some(capture);
        self
    }

    fn attach_relay_capture(&self, relay: &RtpRelay, call_id: &str) {
        let Some(capture) = &self.capture else {
            return;
        };
        if !capture.rtp_enabled() {
            return;
        }
        let sink = capture.sink(call_id);
        for index in 0..relay.stream_count() {
            relay.set_capture_at(index, sink.clone());
        }
    }

    pub(super) fn transfer_context(&self) -> TransferContext {
        TransferContext {
            dialogs: self.dialogs.clone(),
            registry: self.registry.clone(),
            bind_addr: self.bind_addr,
            advertise_ip: self.advertise_ip,
            outbound_tx: self.outbound_tx.clone(),
        }
    }

    pub fn with_ai_bridge(
        mut self,
        bridge: Arc<AiBridge>,
        default_greeting: Option<String>,
        default_listen: bool,
    ) -> Self {
        self.ai_bridge = Some(bridge);
        self.ai_default_greeting = default_greeting;
        self.ai_default_listen = default_listen;
        self
    }

    pub fn with_accounts(mut self, accounts: EndpointStore) -> Self {
        self.accounts = Some(accounts);
        self
    }

    pub(crate) fn with_tenant_mailboxes(
        mut self,
        mailboxes: std::collections::HashSet<String>,
    ) -> Self {
        self.tenant_mailboxes = mailboxes;
        self
    }

    pub(crate) fn require_account_auth(mut self) -> Self {
        self.require_account_auth = true;
        self
    }

    pub fn with_security(mut self, security: SecurityPolicy) -> Self {
        self.security = Some(security);
        self
    }

    pub fn with_dialplan(mut self, dialplan: Dialplan) -> Self {
        self.dialplan = Some(dialplan);
        self
    }

    pub fn with_ivr(mut self, ivr: Arc<IvrStore>) -> Self {
        self.ivr = Some(ivr);
        self
    }

    pub fn with_dialplan_options(mut self, options: DialplanOptions) -> Self {
        self.dialplan_options = options;
        self
    }

    pub fn with_acd(mut self, acd: Arc<AcEngine>) -> Self {
        self.acd = Some(acd);
        self
    }

    pub fn with_webhook_router(mut self, router: WebhookRouter) -> Self {
        self.webhook_router = Some(router);
        self
    }

    fn inbound_trunk(&self, peer: SocketAddr, transport: Transport) -> Option<Trunk> {
        let accounts = self.accounts.as_ref()?;
        let endpoint = accounts.identify_endpoint(peer, transport)?;
        accounts.trunk_for_endpoint(&endpoint.id)
    }

    fn dialplan_context(&self, msg: &SipMessage, peer: SocketAddr, transport: Transport) -> String {
        let caller_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        if let Some(accounts) = &self.accounts {
            if let Some(endpoint) = accounts.endpoint_for_aor(&caller_aor) {
                if let Some(context) = endpoint.context {
                    return context;
                }
            }
            if let Some(endpoint) = accounts.identify_endpoint(peer, transport) {
                if let Some(context) = endpoint.context {
                    return context;
                }
            }
        }
        self.dialplan_options.default_context.clone()
    }

    fn dialplan_route(
        &self,
        msg: &SipMessage,
        target: &str,
        peer: SocketAddr,
        transport: Transport,
    ) -> Result<DialplanRoute, (u16, &'static str)> {
        let Some(dialplan) = &self.dialplan else {
            return Ok(DialplanRoute::Direct);
        };
        let context = self.dialplan_context(msg, peer, transport);
        let caller_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let call_id = msg.header("Call-ID").unwrap_or_default().to_string();
        let mut engine = DialplanEngine::new(dialplan.clone());
        engine.set_variable("EXTEN", target);
        engine.set_variable("CONTEXT", context.clone());
        engine.set_variable("CALLERID(num)", caller_aor.clone());
        engine.set_variable("CALLERID(name)", caller_display_name(msg));
        engine.set_variable("CALLERID", caller_aor.clone());
        engine.set_variable(
            "CHANNEL",
            format!(
                "SIP/{}",
                if caller_aor.is_empty() {
                    peer.ip().to_string()
                } else {
                    caller_aor
                }
            ),
        );
        engine.set_variable("UNIQUEID", call_id);
        let flow = match engine.run(&context, target) {
            Ok(flow) => flow,
            Err(pbx_dialplan::DialplanError::ExtensionNotFound { .. }) => {
                debug!(context = %context, target = %target, "dialplan extension not found");
                return Err((404, "Not Found"));
            }
            Err(error) => {
                warn!(error = %error, context = %context, target = %target, "dialplan execution failed");
                return Err((500, "Server Internal Error"));
            }
        };
        Ok(classify_flow(&flow))
    }

    fn prepare_queue_call(
        &self,
        target: &str,
        queue_name: &str,
        msg: &SipMessage,
    ) -> Option<(String, QueueLegInfo)> {
        let acd = self.acd.as_ref()?;
        let queue = acd.queue_by_name(queue_name)?;
        let queued_call_id = Uuid::new_v4();
        let from = msg.header("From").and_then(uri_user).unwrap_or_default();
        let now = chrono::Utc::now();
        let call = QueuedCall {
            call_id: queued_call_id,
            from,
            to: target.to_string(),
            skills: Vec::new(),
            priority: 0,
            enqueued_at: now,
            queue_start: Some(now),
        };
        if queue.enqueue(call).is_err() {
            warn!(queue = %queue_name, "queue full; rejecting call");
            return None;
        }
        let Some(agent) = acd.select_agent(queue.id()) else {
            queue.remove_call(&queued_call_id, false);
            warn!(queue = %queue_name, "no available agent");
            return None;
        };
        agent.set_state(AgentState::Ringing);
        let extension = agent.extension().to_string();
        let info = QueueLegInfo {
            queue_id: queue.id(),
            queued_call_id,
            agent_id: agent.id(),
        };
        debug!(queue = %queue_name, agent = %extension, "queue call assigned to agent");
        Some((extension, info))
    }

    fn queue_agent_answered(&self, info: &QueueLegInfo) {
        let Some(acd) = self.acd.as_ref() else {
            return;
        };
        if let Some(agent) = acd.get_agent(&info.agent_id) {
            agent.add_call(info.queued_call_id);
        }
        if let Some(queue) = acd.get_queue(&info.queue_id) {
            queue.dequeue_call(&info.queued_call_id);
        }
    }

    fn release_queue_call(&self, info: &QueueLegInfo, abandoned: bool) {
        let Some(acd) = self.acd.as_ref() else {
            return;
        };
        if let Some(agent) = acd.get_agent(&info.agent_id) {
            agent.remove_call(info.queued_call_id);
            agent.set_state(AgentState::Available);
        }
        if let Some(queue) = acd.get_queue(&info.queue_id) {
            queue.remove_call(&info.queued_call_id, abandoned);
        }
    }

    fn locate_audio_file(&self, spec: &str) -> Option<PathBuf> {
        let direct = Path::new(spec);
        if direct.is_absolute() {
            return direct.exists().then(|| direct.to_path_buf());
        }
        if direct.exists() {
            return Some(direct.to_path_buf());
        }
        let dir = self.dialplan_options.sound_dir.as_ref()?;
        let candidates = [dir.join(spec), dir.join(format!("{spec}.wav"))];
        candidates.into_iter().find(|candidate| candidate.exists())
    }

    fn recording_path(&self, spec: &str) -> PathBuf {
        let path = Path::new(spec);
        if path.is_absolute() {
            path.to_path_buf()
        } else if let Some(dir) = &self.dialplan_options.recordings_dir {
            dir.join(spec)
        } else {
            path.to_path_buf()
        }
    }

    fn stop_playback_handles(handles: &Arc<Mutex<Vec<PlaybackHandle>>>) {
        if let Ok(mut handles) = handles.lock() {
            for handle in handles.drain(..) {
                handle.stop();
            }
        }
    }

    fn stop_leg_playback(leg: &CallLeg) {
        Self::stop_playback_handles(&leg.playback_handles);
    }

    fn load_playback_clips(&self, files: &[String], call_id: &str) -> Vec<AudioClip> {
        let mut clips = Vec::new();
        for spec in files {
            let Some(path) = self.locate_audio_file(spec) else {
                warn!(%call_id, file = %spec, "dialplan playback file not found");
                continue;
            };
            let bytes = match std::fs::read(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    warn!(%call_id, file = %spec, %error, "failed to read playback file");
                    continue;
                }
            };
            match AudioClip::from_wav(&bytes) {
                Ok(clip) => clips.push(clip),
                Err(error) => {
                    warn!(%call_id, file = %spec, %error, "failed to decode playback WAV");
                }
            }
        }
        clips
    }

    fn start_recording(
        &self,
        call_id: &str,
        record_file: Option<&str>,
        relay: &RtpRelay,
        caller: pbx_media::codec::PayloadCodec,
        callee: pbx_media::codec::PayloadCodec,
    ) {
        let Some(spec) = record_file else {
            return;
        };
        let path = self.recording_path(spec);
        if relay
            .record_at(0, &path, RecordingMode::Mono, caller, callee)
            .is_some()
        {
            self.registry.send_event(Event::RecordingStarted {
                call_id: call_id.to_string(),
                path: path.display().to_string(),
                mode: "mono".to_string(),
            });
            debug!(%call_id, path = %path.display(), "dialplan recording started");
        } else {
            warn!(%call_id, path = %path.display(), "failed to start dialplan recording");
        }
    }

    fn outbound_trunk(&self, dialed: &str) -> Option<Trunk> {
        self.accounts
            .as_ref()?
            .trunk_for_number(dialed)
            .filter(|trunk| !trunk.targets.is_empty())
    }

    /// Codec preference configured for the callee side of a call.
    fn callee_codec_preference(&self, target: &str) -> Vec<pbx_media::codec::Codec> {
        let Some(accounts) = &self.accounts else {
            return Vec::new();
        };
        if let Some(endpoint) = accounts.endpoint_for_aor(target) {
            return negotiation::endpoint_codecs(Some(&endpoint));
        }
        self.outbound_trunk(target)
            .and_then(|trunk| accounts.endpoint(&trunk.endpoint))
            .map(|endpoint| negotiation::endpoint_codecs(Some(&endpoint)))
            .unwrap_or_default()
    }

    /// Configure relay transcoding and DTMF payload types from the callee
    /// answer, returning the format overrides presented back to the caller.
    fn apply_codec_plan(
        &self,
        call_id: &str,
        plan: &[StreamPlan],
        answer: &SdpSession,
        relay: &RtpRelay,
    ) -> Vec<Option<Vec<CodecFormat>>> {
        for (index, stream) in plan.iter().enumerate() {
            if !stream.transcodes() {
                continue;
            }
            let Some(caller) = stream.caller else {
                continue;
            };
            let Some(callee) = negotiation::chosen_from_answer(answer, index) else {
                continue;
            };
            if let Err(error) = relay.set_codecs_at(index, Some(caller), Some(callee)) {
                warn!(%call_id, stream = index, %error, "failed to configure RTP transcoding");
                continue;
            }
            relay.set_dtmf_at(index, stream.caller_dtmf, stream.callee_dtmf);
            debug!(
                %call_id,
                stream = index,
                caller = %caller.codec,
                callee = %callee.codec,
                "negotiated media transcoding"
            );
        }
        negotiation::answer_overrides(plan, answer)
    }

    fn trunk_caller_id(&self, trunk: &Trunk) -> Option<String> {
        if let Some(caller_id) = &trunk.caller_id {
            return Some(caller_id.clone());
        }
        self.accounts
            .as_ref()
            .and_then(|accounts| accounts.endpoint(&trunk.endpoint))
            .and_then(|endpoint| endpoint.caller_id)
    }

    fn build_forward_invite(
        &self,
        msg: &SipMessage,
        callee_tag: &str,
        transport: Transport,
    ) -> SipMessage {
        let mut fwd = msg.clone();
        strip_authorization(&mut fwd);
        self.pop_own_route(&mut fwd);
        let via = if transport == Transport::Udp {
            format!(
                "SIP/2.0/UDP {};branch={};rport",
                self.bind_addr,
                new_branch()
            )
        } else {
            format!(
                "SIP/2.0/{} {};branch={}",
                transport.as_sip_token(),
                self.bind_addr,
                new_branch()
            )
        };
        fwd.push_header("Via", &via);
        fwd.push_header("Record-Route", &format!("<sip:{};lr>", self.bind_addr));
        fwd.set_header("Max-Forwards", &decremented_max_forwards(msg));
        if let Some(from_hdr) = msg.header("From") {
            fwd.set_header("From", &replace_tag(from_hdr, callee_tag));
        }
        if fwd.header("Contact").is_some() {
            fwd.set_header("Contact", &b2bua_contact(self.bind_addr));
        }
        fwd
    }

    fn build_trunk_invite(
        &self,
        msg: &SipMessage,
        target_user: &str,
        trunk: &Trunk,
        callee_tag: &str,
        target: SocketAddr,
    ) -> SipMessage {
        let mut fwd = self.build_forward_invite(msg, callee_tag, Transport::Udp);
        let uri = sip_uri_for_target(target_user, target);
        if let StartLine::Request { request_uri, .. } = &mut fwd.start {
            *request_uri = uri;
        }
        if let Some(caller_id) = self.trunk_caller_id(trunk) {
            let base = format_caller_id(&caller_id, self.bind_addr.ip());
            fwd.set_header("From", &replace_tag(&base, callee_tag));
            fwd.headers
                .retain(|header| !header.name.eq_ignore_ascii_case("P-Asserted-Identity"));
            fwd.set_header("P-Asserted-Identity", &base);
        }
        fwd
    }

    pub(crate) fn with_tenant_limits(mut self, limits: TenantLimits) -> Self {
        self.tenant_admission = Some(Mutex::new(TenantAdmission::new(limits)));
        self
    }

    pub(crate) fn with_carrier_accounting(mut self) -> Self {
        self.carrier_accounting = Some(Mutex::default());
        self
    }

    pub(crate) fn with_carrier_breaker(mut self, config: CarrierBreakerConfig) -> Self {
        self.carrier_accounting
            .get_or_insert_with(Mutex::default)
            .get_mut()
            .unwrap_or_else(|err| err.into_inner())
            .set_breaker(config);
        self
    }

    pub(crate) fn with_carrier_limits(mut self, limits: HashMap<String, TenantLimits>) -> Self {
        self.carrier_accounting
            .get_or_insert_with(Mutex::default)
            .get_mut()
            .unwrap_or_else(|err| err.into_inner())
            .set_limits(limits);
        self
    }

    fn next_wholesale_hop(
        &self,
        hops: &mut VecDeque<WholesaleHop>,
        attempt_key: Option<&str>,
    ) -> Option<WholesaleHop> {
        let mut accounting = self.carrier_accounting();
        let now = Instant::now();
        while let Some(hop) = hops.pop_front() {
            let allowed = accounting.as_mut().is_none_or(|state| match attempt_key {
                Some(key) => {
                    if !state.start(key, &hop.carrier, now) {
                        return false;
                    }
                    state.pin_rate(key, &hop.rate_currency, hop.rate_micros_per_minute);
                    true
                }
                None => state.allows(&hop.carrier, now),
            });
            if allowed {
                return Some(hop);
            }
        }
        None
    }

    fn carrier_accounting(&self) -> Option<MutexGuard<'_, CarrierAccounting>> {
        self.carrier_accounting
            .as_ref()
            .map(|state| state.lock().unwrap_or_else(|err| err.into_inner()))
    }

    pub(crate) fn carrier_metrics(&self, carrier: &str) -> Option<CarrierMetrics> {
        self.carrier_accounting()?.snapshot(carrier)
    }

    pub(crate) fn handle_carrier_timeout(&self, timeout: &TimedOut, now: Instant) -> Vec<Outbound> {
        let Some(expired) = &timeout.pending_invite else {
            return Vec::new();
        };
        let key = dialog_key(&expired.call_id, &expired.from_tag);
        let Some(leg) = self.dialogs.get(&key).map(|leg| leg.clone()) else {
            return Vec::new();
        };
        let Some(invite) = leg.invite_request.as_ref() else {
            return Vec::new();
        };
        if leg.remote_addr != timeout.peer
            || invite
                .header("Via")
                .and_then(|via| parameter(via, "branch"))
                .as_deref()
                != Some(timeout.branch.as_str())
        {
            return Vec::new();
        }
        let caller_key = &leg.peer_key;
        let Some(caller) = self.dialogs.get(caller_key).map(|leg| leg.clone()) else {
            return Vec::new();
        };
        if caller.peer_key != key
            || !self
                .carrier_accounting()
                .is_some_and(|mut accounting| accounting.timeout(&key, now))
        {
            return Vec::new();
        }
        if let Some(outbound) = self.try_trunk_failover(&expired.call_id, &key, caller_key) {
            return outbound;
        }

        let response = response_to(invite, 504, "Server Time-out");
        let outbound = self.forward_response_to_peer(&response, &caller);
        self.registry
            .set_call_state(expired.call_id.clone(), CallState::Terminated);
        self.remove_dialog(&key);
        self.remove_dialog(caller_key);
        self.trunk_limits.release_call(&expired.call_id);
        vec![outbound]
    }

    pub(crate) fn ranked_call_state(&self, call_id: &str) -> Option<CallState> {
        let key = self.find_caller_key(call_id)?;
        self.dialogs.get(&key).map(|leg| leg.dialog.state)
    }

    pub(crate) fn answered_carrier_rate(&self, call_id: &str) -> Option<AnsweredCarrierRate> {
        let key = self.find_caller_key(call_id)?;
        let carrier_key = self.dialogs.get(&key)?.peer_key.clone();
        self.carrier_accounting()?.answered_rate(&carrier_key)
    }

    pub(crate) fn end_ranked_call(&self, call_id: &str) -> Vec<Outbound> {
        let Some(key) = self.find_caller_key(call_id) else {
            return Vec::new();
        };
        let Some(caller) = self.dialogs.get(&key).map(|leg| leg.clone()) else {
            return Vec::new();
        };
        let Some(carrier) = self.dialogs.get(&caller.peer_key).map(|leg| leg.clone()) else {
            return Vec::new();
        };
        let Some(invite) = carrier.invite_request.as_ref() else {
            return Vec::new();
        };
        if carrier.dialog.state != CallState::Established
            || !self
                .carrier_accounting()
                .is_some_and(|accounting| accounting.is_answered(&caller.peer_key))
        {
            return Vec::new();
        }
        let from = invite.header("From").unwrap_or_default();
        let to = invite.header("To").unwrap_or_default();
        let invite_cseq = invite
            .header("CSeq")
            .and_then(|it| it.split_whitespace().next())
            .and_then(|it| it.parse::<u32>().ok())
            .unwrap_or_default();
        let outbound = [(&caller, to, from, 0), (&carrier, from, to, invite_cseq)]
            .into_iter()
            .map(|(leg, from, to, cseq)| {
                let uri = sip_uri_for_target(
                    &uri_user(to).unwrap_or_else(|| "remote".into()),
                    leg.remote_addr,
                );
                let mut bye = SipMessage::new_request(Method::Bye, &uri);
                bye.set_header(
                    "Via",
                    &format!("SIP/2.0/UDP {};branch={}", self.bind_addr, new_branch()),
                );
                bye.set_header("From", &replace_tag(from, &leg.dialog.local_tag));
                bye.set_header(
                    "To",
                    &replace_tag(to, leg.dialog.remote_tag.as_deref().unwrap_or_default()),
                );
                bye.set_header("Call-ID", call_id);
                bye.set_header(
                    "CSeq",
                    &format!("{} BYE", leg.dialog.local_cseq.max(cseq).saturating_add(1)),
                );
                bye.set_header("Max-Forwards", "70");
                Outbound {
                    bytes: bye.into_bytes(),
                    addr: leg.remote_addr,
                }
            })
            .collect();
        self.registry
            .set_call_state(call_id.to_owned(), CallState::Terminated);
        self.remove_dialog(&caller.peer_key);
        self.remove_dialog(&key);
        self.trunk_limits.release_call(call_id);
        outbound
    }

    fn try_trunk_failover(
        &self,
        call_id: &str,
        failed_key: &str,
        caller_key: &str,
    ) -> Option<Vec<Outbound>> {
        let callee_tag = new_local_tag();
        let new_key = dialog_key(call_id, &callee_tag);
        let (target, trunk, original_invite, hop) = {
            let mut pending = self.trunk_routes.get_mut(call_id)?;
            let hop = self.next_wholesale_hop(&mut pending.wholesale, Some(&new_key));
            if pending.targets.is_empty() && hop.is_none() {
                drop(pending);
                self.trunk_routes.remove(call_id);
                return None;
            }
            let (target, trunk) = if let Some(hop) = &hop {
                (hop.target, hop.trunk())
            } else {
                (pending.targets.remove(0), pending.trunk.clone())
            };
            let original_invite = pending.original_invite.clone();
            let empty = pending.targets.is_empty() && pending.wholesale.is_empty();
            drop(pending);
            if empty {
                self.trunk_routes.remove(call_id);
            }
            (target, trunk, original_invite, hop)
        };
        let target_user = original_invite
            .request_uri()
            .and_then(uri_user)
            .unwrap_or_default();
        let number = hop
            .as_ref()
            .map_or(target_user.as_str(), |hop| hop.number.as_str());
        let mut fwd =
            self.build_trunk_invite(&original_invite, number, &trunk, &callee_tag, target);
        if let Some(hop) = &hop {
            hop.edit(&mut fwd);
        }
        let failed_relay = self
            .dialogs
            .get(failed_key)
            .and_then(|leg| leg.relay.clone());
        let codecs = self
            .dialogs
            .get(caller_key)
            .map(|leg| leg.codecs.clone())
            .unwrap_or_default();
        if let Some(relay) = &failed_relay {
            let is_sdp = fwd
                .header("Content-Type")
                .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"));
            if is_sdp && !fwd.body.is_empty() {
                if let Some(session) = SdpSession::parse(&fwd.body) {
                    let media_count = session.media.len();
                    let relay_addrs: Vec<SocketAddr> = (0..media_count)
                        .filter_map(|index| relay.callee_addr_at(index, self.advertise_ip).ok())
                        .collect();
                    let crypto_overrides: Vec<Option<CryptoAttribute>> = (0..media_count)
                        .map(|index| relay.callee_crypto_at(index))
                        .collect();
                    let format_overrides = negotiation::offer_overrides(&codecs);
                    if relay_addrs.len() == media_count {
                        if let Some(rewritten) = session.rewrite_streams_with_formats(
                            self.advertise_ip,
                            &relay_addrs,
                            &crypto_overrides,
                            &format_overrides,
                        ) {
                            fwd.body = rewritten;
                            fwd.set_header("Content-Length", &fwd.body.len().to_string());
                        }
                    }
                }
            }
        }
        let mut uac_dialog = Dialog::new_uac(call_id.to_string(), callee_tag.clone(), 1);
        uac_dialog.target = fwd.request_uri().map(str::to_owned);
        self.insert_dialog(
            new_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: target,
                relay: failed_relay,
                peer_key: caller_key.to_string(),
                invite_request: Some(fwd.clone()),
                codecs,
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
        if let Some(mut caller_leg) = self.dialogs.get_mut(caller_key) {
            caller_leg.peer_key = new_key;
        }
        self.remove_dialog(failed_key);
        debug!(call_id = %call_id, target = %target, "trunk failover to next target");
        Some(vec![Outbound {
            bytes: fwd.into_bytes(),
            addr: target,
        }])
    }

    fn auths_for_aor_or_peer(
        &self,
        aor: &str,
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<pbx_core::Auth> {
        let Some(accounts) = &self.accounts else {
            return Vec::new();
        };
        let endpoint = accounts.endpoint_for_aor(aor).or_else(|| {
            if self.require_account_auth {
                None
            } else {
                accounts.identify_endpoint(peer, transport)
            }
        });
        endpoint
            .map(|endpoint| accounts.auths_for_endpoint(&endpoint.id))
            .unwrap_or_default()
    }

    fn issue_nonce(&self) -> String {
        self.nonces
            .retain(|_, entry| entry.issued_at.elapsed() < NONCE_LIFETIME);
        let nonce = format!("{}{:x}", crate::message::new_token("n"), fastrand::u64(..));
        self.nonces.insert(
            nonce.clone(),
            NonceEntry {
                issued_at: Instant::now(),
                last_nc: HashMap::new(),
            },
        );
        nonce
    }

    fn verify_request_auth(
        &self,
        auth: &pbx_core::Auth,
        cred: &digest::DigestCredentials,
        method: &str,
        request_uri: &str,
    ) -> AuthOutcome {
        let Some(mut entry) = self.nonces.get_mut(&cred.nonce) else {
            return AuthOutcome::Stale;
        };
        if entry.issued_at.elapsed() >= NONCE_LIFETIME {
            drop(entry);
            self.nonces.remove(&cred.nonce);
            return AuthOutcome::Stale;
        }
        if !digest::verify_digest(auth, cred, method, request_uri) {
            return AuthOutcome::Rejected;
        }
        let qop_auth = cred
            .qop
            .as_deref()
            .is_some_and(|qop| qop.eq_ignore_ascii_case("auth"));
        if qop_auth {
            let Some(nc_str) = cred.nc.as_deref() else {
                return AuthOutcome::Rejected;
            };
            let Some(cnonce) = cred.cnonce.as_deref() else {
                return AuthOutcome::Rejected;
            };
            let Ok(nc) = u32::from_str_radix(nc_str.trim(), 16) else {
                return AuthOutcome::Rejected;
            };
            let last = entry.last_nc.get(cnonce).copied().unwrap_or(0);
            if nc <= last {
                return AuthOutcome::Rejected;
            }
            entry.last_nc.insert(cnonce.to_string(), nc);
            AuthOutcome::Accepted
        } else {
            drop(entry);
            self.nonces.remove(&cred.nonce);
            AuthOutcome::Accepted
        }
    }

    fn record_auth_failure(&self, ip: IpAddr, username: Option<&str>) {
        let events = match &self.security {
            Some(security) => security.record_auth_failure(ip, username, Instant::now()),
            None => vec![SecurityEvent::AuthFailed {
                ip,
                username: username.map(str::to_owned),
            }],
        };
        for event in events {
            warn!(target: "rusterisk::security", "{}", event.log_line());
        }
    }

    fn check_endpoint_auth(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        auths: &[pbx_core::Auth],
    ) -> Result<(), Vec<Outbound>> {
        if auths.is_empty() {
            return if self.require_account_auth {
                Err(self.reject(msg, peer, 403, "Forbidden"))
            } else {
                Ok(())
            };
        }
        let method = msg
            .method()
            .map(|method| method.as_str().to_ascii_uppercase())
            .unwrap_or_default();
        let request_uri = msg.request_uri().unwrap_or("");
        let mut selected = None;
        let mut stale = false;
        let mut attempted_username = None;
        let mut auth_failed = false;
        if let Some(header) = msg.header("Authorization") {
            if let Some(cred) = digest::parse_authorization(header) {
                attempted_username = Some(cred.username.clone());
                if let Some(auth) = auths.iter().find(|auth| auth.username == cred.username) {
                    match self.verify_request_auth(auth, &cred, &method, request_uri) {
                        AuthOutcome::Accepted => {
                            if let Some(security) = &self.security {
                                security.record_auth_success(peer.ip());
                            }
                            return Ok(());
                        }
                        AuthOutcome::Stale => {
                            stale = true;
                            auth_failed = true;
                        }
                        AuthOutcome::Rejected => auth_failed = true,
                    }
                    selected = Some(auth);
                } else {
                    auth_failed = true;
                }
            } else {
                auth_failed = true;
            }
        }
        if auth_failed {
            self.record_auth_failure(peer.ip(), attempted_username.as_deref());
        }
        let Some(auth) = selected.or_else(|| auths.first()) else {
            return Ok(());
        };
        let realm = digest::effective_realm(auth);
        let nonce = self.issue_nonce();
        let mut challenge = digest::challenge_value(realm, &nonce, auth.scheme);
        if stale {
            challenge.push_str(", stale=true");
        }
        let mut resp = response_to(msg, 401, "Unauthorized");
        resp.set_header("WWW-Authenticate", &challenge);
        resp.set_header("Server", "Rusterisk/0.1");
        Err(vec![Outbound {
            bytes: resp.into_bytes(),
            addr: peer,
        }])
    }

    async fn precheck_webhook(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        transport: Transport,
    ) -> WebhookPrecheck {
        let Some(router) = &self.webhook_router else {
            return WebhookPrecheck::NotApplicable;
        };
        if !msg.is_request() || msg.method() != Some(&Method::Invite) {
            return WebhookPrecheck::NotApplicable;
        }
        if msg.header("Replaces").is_some() {
            return WebhookPrecheck::NotApplicable;
        }
        if msg.header("To").and_then(extract_tag).is_some() {
            return WebhookPrecheck::NotApplicable;
        }
        let Some(call_id) = msg.header("Call-ID").map(str::to_owned) else {
            return WebhookPrecheck::NotApplicable;
        };
        let Some(target) = msg.request_uri().and_then(uri_user) else {
            return WebhookPrecheck::NotApplicable;
        };
        let caller_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let auths = self.auths_for_aor_or_peer(&caller_aor, peer, transport);
        if !auths.is_empty() && msg.header("Authorization").is_none() {
            return WebhookPrecheck::NotApplicable;
        }
        if let Some(denied) = self.check_security_request(msg, &Method::Invite, peer) {
            return WebhookPrecheck::Denied(denied);
        }
        let context = self.dialplan_context(msg, peer, transport);
        let request = RouteWebhookRequest {
            call_id: call_id.clone(),
            from: caller_aor,
            to: target,
            context: Some(context),
        };
        match router.fetch_route(&request).await {
            Ok(response) => WebhookPrecheck::Proceed {
                call_id,
                route: webhook_response_route(response),
            },
            Err(error) => {
                warn!(%error, call_id = %call_id, "routing webhook failed; falling back");
                WebhookPrecheck::Proceed {
                    call_id,
                    route: None,
                }
            }
        }
    }

    pub async fn handle_with_media(&self, bytes: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        self.handle_with_media_on(bytes, peer, Transport::Udp).await
    }

    pub async fn handle_with_media_on(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<Outbound> {
        self.handle_media(bytes, peer, transport, false).await
    }

    pub(crate) async fn handle_pinned_media(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<Outbound> {
        self.handle_media(bytes, peer, transport, true).await
    }

    async fn handle_media(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        transport: Transport,
        pinned: bool,
    ) -> Vec<Outbound> {
        let secure = pinned && transport == Transport::Tls;
        let parsed = parse_message(bytes);
        if let Ok(msg) = &parsed {
            if let Some(out) = self.drain_rejection(msg, peer) {
                return apply_nat_to_responses(out);
            }
        }
        let precheck = match &parsed {
            Ok(msg) => self.precheck_webhook(msg, peer, transport).await,
            Err(_) => WebhookPrecheck::NotApplicable,
        };
        let mut out = match precheck {
            WebhookPrecheck::NotApplicable => self.handle_transport(bytes, peer, transport),
            WebhookPrecheck::Denied(out) => apply_nat_to_responses(out),
            WebhookPrecheck::Proceed { call_id, route } => {
                if let Some(route) = route {
                    self.pending_routes.insert(call_id.clone(), route);
                }
                let out = apply_nat_to_responses(
                    self.handle_transport_inner_checked(bytes, peer, transport, false, None),
                );
                self.pending_routes.remove(&call_id);
                out
            }
        };
        let Ok(msg) = parsed else {
            return out;
        };
        let Some(call_id) = msg.header("Call-ID").map(str::to_owned) else {
            return out;
        };
        let is_offer = msg.is_request() && msg.method() == Some(&Method::Invite);
        let is_answer = !msg.is_request()
            && msg
                .status_code()
                .is_some_and(|code| (200..300).contains(&code))
            && cseq_method(&msg) == Some(Method::Invite);
        if !is_offer && !is_answer {
            return out;
        }
        if pinned
            && !out.iter().any(|packet| {
                parse_message(&packet.bytes).is_ok_and(|message| {
                    (!message.body.is_empty() && message.body == msg.body)
                        || (is_offer
                            && message.status_code() == Some(100)
                            && self.voicemail_sessions.contains_key(&call_id))
                })
            })
        {
            return out;
        }
        let Some(content_type) = msg
            .header("Content-Type")
            .filter(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .map(str::to_owned)
        else {
            return out;
        };
        if msg.body.is_empty() {
            return out;
        }
        let Some(session) = SdpSession::parse(&msg.body) else {
            return out;
        };
        let media_count = session.media.len();
        let Some(caller_key) = self.find_caller_key(&call_id) else {
            return out;
        };
        let Some(caller_leg) = self.dialogs.get(&caller_key).map(|leg| leg.clone()) else {
            return out;
        };
        if is_offer
            && (caller_leg.local_playback.is_some() || caller_leg.local_ai.is_some())
            && caller_leg.relay.is_none()
        {
            let from_tag = msg.header("From").and_then(extract_tag);
            if from_tag.as_deref() == caller_leg.dialog.remote_tag.as_deref()
                && (!pinned || caller_leg.remote_addr == peer)
            {
                out.extend(
                    self.answer_local_ivr(
                        &msg,
                        peer,
                        &call_id,
                        &caller_key,
                        &caller_leg,
                        &session,
                        &content_type,
                        pinned,
                    )
                    .await,
                );
            }
            return out;
        }
        let callee_keys = self.find_callee_keys(&call_id);
        if callee_keys.is_empty() {
            return out;
        }

        if is_offer {
            let from_tag = msg.header("From").and_then(extract_tag);
            if from_tag.as_deref() != caller_leg.dialog.remote_tag.as_deref() {
                return out;
            }
            let target = caller_leg
                .route_target
                .clone()
                .unwrap_or_else(|| msg.request_uri().and_then(uri_user).unwrap_or_default());
            let callee_preference = self.callee_codec_preference(&target);
            let codecs = negotiation::plan_for_offer(&session, &callee_preference);
            if let Some(mut leg) = self.dialogs.get_mut(&caller_key) {
                leg.codecs = codecs.clone();
            }
            let existing = caller_leg.relay.clone().or_else(|| {
                callee_keys
                    .iter()
                    .find_map(|key| self.dialogs.get(key).and_then(|leg| leg.relay.clone()))
            });
            let relay = match existing {
                Some(relay) => relay,
                None => match if pinned {
                    RtpRelay::bind_pinned_streams(self.media_bind_ip, media_count).await
                } else {
                    RtpRelay::bind_streams(self.media_bind_ip, media_count).await
                } {
                    Ok(relay) => {
                        let relay = Arc::new(relay);
                        self.attach_relay_capture(&relay, &call_id);
                        if let Some(mut leg) = self.dialogs.get_mut(&caller_key) {
                            if leg.relay.is_none() {
                                leg.relay = Some(relay.clone());
                            }
                        }
                        for key in &callee_keys {
                            if let Some(mut leg) = self.dialogs.get_mut(key) {
                                if leg.relay.is_none() {
                                    leg.relay = Some(relay.clone());
                                }
                            }
                        }
                        relay
                    }
                    Err(error) => {
                        warn!(%error, %call_id, "failed to bind RTP relay");
                        return out;
                    }
                },
            };
            if relay.stream_count() < media_count {
                warn!(
                    %call_id,
                    streams = relay.stream_count(),
                    media = media_count,
                    "relay has too few streams for SDP offer"
                );
                return out;
            }
            let mut relay_addrs = Vec::with_capacity(media_count);
            for index in 0..media_count {
                let Ok(relay_addr) = relay.callee_addr_at(index, self.advertise_ip) else {
                    return out;
                };
                relay_addrs.push(relay_addr);
            }
            let mut crypto_overrides = Vec::with_capacity(media_count);
            for (index, media) in session.media.iter().enumerate() {
                let override_attr = match &media.crypto {
                    Some(caller_attr) => {
                        let Ok(callee_attr) =
                            CryptoAttribute::random(caller_attr.tag, caller_attr.suite)
                        else {
                            warn!(%call_id, "failed to generate callee SRTP key");
                            return out;
                        };
                        if let Err(error) =
                            relay.set_srtp_at(index, Some(caller_attr), Some(&callee_attr))
                        {
                            warn!(%call_id, error = %error, "failed to configure SRTP relay");
                            return out;
                        }
                        Some(callee_attr)
                    }
                    None => {
                        let _ = relay.set_srtp_at(index, None, None);
                        None
                    }
                };
                crypto_overrides.push(override_attr);
            }
            let format_overrides = negotiation::offer_overrides(&codecs);
            let Some(rewritten) = session.rewrite_streams_with_formats(
                self.advertise_ip,
                &relay_addrs,
                &crypto_overrides,
                &format_overrides,
            ) else {
                return out;
            };
            if !secure {
                for endpoint in session.media_endpoints().unwrap_or_default() {
                    relay.set_peer_at(endpoint.index, true, endpoint.addr);
                }
            }
            let callee_addrs: Vec<SocketAddr> = callee_keys
                .iter()
                .filter_map(|key| self.dialogs.get(key).map(|leg| leg.remote_addr))
                .collect();
            for item in &mut out {
                if !callee_addrs.contains(&item.addr) {
                    continue;
                }
                let Ok(mut fwd) = parse_message(&item.bytes) else {
                    continue;
                };
                if fwd.is_request() && fwd.method() == Some(&Method::Invite) {
                    fwd.body = rewritten.clone();
                    fwd.set_header("Content-Type", &content_type);
                    fwd.set_header("Content-Length", &fwd.body.len().to_string());
                    item.bytes = fwd.into_bytes();
                }
            }
        } else {
            let from_tag = msg.header("From").and_then(extract_tag);
            let winning_key = from_tag
                .as_deref()
                .map(|tag| dialog_key(&call_id, tag))
                .filter(|key| self.dialogs.contains_key(key));
            let winning_relay = winning_key
                .as_ref()
                .and_then(|key| self.dialogs.get(key).and_then(|leg| leg.relay.clone()));
            let Some(relay) = caller_leg.relay.clone().or(winning_relay).or_else(|| {
                callee_keys
                    .iter()
                    .find_map(|key| self.dialogs.get(key).and_then(|leg| leg.relay.clone()))
            }) else {
                return out;
            };
            if relay.stream_count() < media_count {
                return out;
            }
            let mut relay_addrs = Vec::with_capacity(media_count);
            for index in 0..media_count {
                let Ok(relay_addr) = relay.caller_addr_at(index, self.advertise_ip) else {
                    return out;
                };
                relay_addrs.push(relay_addr);
            }
            let mut crypto_overrides = Vec::with_capacity(media_count);
            let mut secure_caller = None;
            for index in 0..media_count {
                let caller_rx = relay.caller_crypto_at(index);
                let override_attr = if secure {
                    if media_count != 1 || relay.peer_addr_at(index, false).is_some() {
                        return out;
                    }
                    let Some((caller_rx, callee_tx, callee_rx)) = caller_rx
                        .zip(relay.callee_crypto_at(index))
                        .zip(session.media[index].crypto.as_ref())
                        .map(|((caller_rx, callee_tx), callee_rx)| {
                            (caller_rx, callee_tx, callee_rx)
                        })
                    else {
                        return out;
                    };
                    if callee_rx.tag != callee_tx.tag || callee_rx.suite != callee_tx.suite {
                        return out;
                    }
                    let Some(addr) = caller_leg
                        .dialog
                        .remote_sdp
                        .as_deref()
                        .and_then(|sdp| SdpSession::parse(sdp.as_bytes()))
                        .and_then(|session| session.audio_addr())
                    else {
                        return out;
                    };
                    let Ok(caller_tx) = CryptoAttribute::random(caller_rx.tag, caller_rx.suite)
                    else {
                        return out;
                    };
                    if relay
                        .set_sdes_directions_at(
                            index, &caller_rx, &caller_tx, callee_rx, &callee_tx,
                        )
                        .is_err()
                    {
                        return out;
                    }
                    secure_caller = Some(addr);
                    Some(caller_tx)
                } else {
                    caller_rx
                };
                crypto_overrides.push(override_attr);
            }
            let mut plan = caller_leg.codecs.clone();
            for (index, stream) in plan.iter_mut().enumerate() {
                stream.callee_dtmf = negotiation::answered_dtmf_pt(&session, index);
            }
            if let Some(mut leg) = self.dialogs.get_mut(&caller_key) {
                leg.codecs = plan.clone();
            }
            let format_overrides = self.apply_codec_plan(&call_id, &plan, &session, &relay);
            let caller_session = caller_leg
                .dialog
                .remote_sdp
                .as_deref()
                .and_then(|body| SdpSession::parse(body.as_bytes()));
            let caller_payload = caller_session.as_ref().and_then(|sdp| {
                sdp.media
                    .first()
                    .filter(|media| media.kind == "audio")
                    .and_then(|media| negotiation::choose_codec(&media.codec_formats()))
            });
            if let (Some(caller), Some(callee)) =
                (caller_payload, negotiation::chosen_from_answer(&session, 0))
            {
                self.start_recording(
                    &call_id,
                    caller_leg.record_file.as_deref(),
                    &relay,
                    caller,
                    callee,
                );
            }
            let Some(rewritten) = session.rewrite_streams_with_formats(
                self.advertise_ip,
                &relay_addrs,
                &crypto_overrides,
                &format_overrides,
            ) else {
                return out;
            };
            if let Some(addr) = secure_caller {
                relay.set_peer_at(0, true, addr);
            }
            for endpoint in session.media_endpoints().unwrap_or_default() {
                relay.set_peer_at(endpoint.index, false, endpoint.addr);
            }
            let status = msg.status_code();
            for item in &mut out {
                if item.addr != caller_leg.remote_addr {
                    continue;
                }
                let Ok(mut fwd) = parse_message(&item.bytes) else {
                    continue;
                };
                if !fwd.is_request() && fwd.status_code() == status {
                    fwd.body = rewritten.clone();
                    fwd.set_header("Content-Type", &content_type);
                    fwd.set_header("Content-Length", &fwd.body.len().to_string());
                    item.bytes = fwd.into_bytes();
                    break;
                }
            }
        }
        out
    }

    async fn start_ai_session(
        &self,
        call_id: &str,
        caller_key: &str,
        ai: &AiInvocation,
        relay: &Arc<RtpRelay>,
        payload: pbx_media::codec::PayloadCodec,
        playback_handles: Arc<Mutex<Vec<PlaybackHandle>>>,
    ) {
        let Some(bridge) = self.ai_bridge.clone() else {
            warn!(%call_id, "AI dialplan app invoked but AI bridge is disabled");
            return;
        };
        let mut config = bridge.default_config().clone();
        if let Some(language) = &ai.language {
            config.language = language.clone();
        }
        if let Some(voice) = &ai.voice {
            config.tts_voice = Some(voice.clone());
        }
        let session_id = match bridge
            .create_session(pbx_acd::call_uuid(call_id), Some(config))
            .await
        {
            Ok(id) => id,
            Err(error) => {
                warn!(%call_id, %error, "failed to create AI bridge session");
                return;
            }
        };
        let Some(session) = bridge.get_session(&session_id) else {
            return;
        };

        let mut events = session.subscribe();
        let registry = self.registry.clone();
        let call_ref = call_id.to_string();
        let relay_for_events = relay.clone();
        let handles_for_events = playback_handles.clone();
        let event_session_id = session_id;
        let playback_session = session.clone();
        let bridge_for_events = bridge.clone();
        let transfer_ctx = self.transfer_context();
        let transfer_target = ai.transfer.clone();
        let transfer_on = ai
            .transfer_on
            .clone()
            .map(|keyword| keyword.to_ascii_lowercase());
        let caller_key_for_events = caller_key.to_string();
        let transferred = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::TtsAudio { audio, .. }) => {
                        if !playback_session.is_speaking() {
                            continue;
                        }
                        let samples = pcm_bytes_to_i16(&audio.data);
                        if samples.is_empty() {
                            continue;
                        }
                        let clip = AudioClip::from_pcm(samples, audio.format.sample_rate());
                        let source = Playlist::from_clip(clip, false).play();
                        if let Some(handle) = relay_for_events.play_at(0, true, source, payload) {
                            if let Ok(mut handles) = handles_for_events.lock() {
                                handles.push(handle);
                            }
                        }
                    }
                    Ok(SessionEvent::TtsInterrupted {
                        session_id: interrupted,
                    }) => {
                        if interrupted == event_session_id {
                            Self::stop_playback_handles(&handles_for_events);
                            registry.send_event(Event::AiInterrupted {
                                call_id: call_ref.clone(),
                                session_id: event_session_id.to_string(),
                            });
                        }
                    }
                    Ok(SessionEvent::Transcript {
                        text,
                        is_final,
                        confidence,
                        ..
                    }) => {
                        registry.send_event(Event::AiTranscript {
                            call_id: call_ref.clone(),
                            session_id: event_session_id.to_string(),
                            text: text.clone(),
                            is_final,
                            confidence,
                        });
                        if is_final {
                            if let Some(target) = transfer_target.clone() {
                                let matches = transfer_on.as_ref().map_or(true, |keyword| {
                                    text.to_ascii_lowercase().contains(keyword)
                                });
                                if matches
                                    && !transferred.swap(true, std::sync::atomic::Ordering::Relaxed)
                                {
                                    Self::stop_playback_handles(&handles_for_events);
                                    relay_for_events.clear_tap_at(0, Direction::Caller);
                                    if let Some(active) =
                                        bridge_for_events.get_session(&event_session_id)
                                    {
                                        active.end("transferred".to_string()).await;
                                    }
                                    bridge_for_events.remove_session(&event_session_id);
                                    if let Err(error) = transfer_ctx.transfer_invite(
                                        &call_ref,
                                        &caller_key_for_events,
                                        &target,
                                    ) {
                                        warn!(call_id = %call_ref, %error, "AI transfer failed");
                                    } else {
                                        debug!(
                                            call_id = %call_ref,
                                            target = %target,
                                            "AI transfer initiated"
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Ok(SessionEvent::Error { error, .. }) => {
                        warn!(call_id = %call_ref, %error, "AI bridge session error");
                    }
                    Ok(_) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(call_id = %call_ref, skipped, "AI bridge event subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        if ai.listen && self.ai_default_listen {
            if let Some(mut pcm_rx) = relay.tap_at(0, Direction::Caller, payload) {
                let audio_session = session.clone();
                let call_ref = call_id.to_string();
                tokio::spawn(async move {
                    while let Some(pcm) = pcm_rx.recv().await {
                        if let Err(error) = audio_session.push_audio(&pcm).await {
                            debug!(%call_ref, %error, "AI bridge audio push stopped");
                            break;
                        }
                    }
                });
            }
        }

        let greeting = ai
            .greeting
            .clone()
            .or_else(|| self.ai_default_greeting.clone());
        if let Some(greeting) = greeting.filter(|text| !text.trim().is_empty()) {
            if let Err(error) = session.speak(&greeting).await {
                warn!(%call_id, %error, "AI bridge greeting failed");
            }
        }

        if let Some(mut leg) = self.dialogs.get_mut(caller_key) {
            leg.ai_session = Some(session_id);
        }
        debug!(%call_id, session_id = %session_id, "AI bridge session started");
    }

    fn stop_leg_ai(&self, leg: &CallLeg) {
        let Some(session_id) = leg.ai_session else {
            return;
        };
        let Some(bridge) = self.ai_bridge.clone() else {
            return;
        };
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            if let Some(session) = bridge.get_session(&session_id) {
                session.end("call ended".to_string()).await;
            }
            bridge.remove_session(&session_id);
        });
    }

    async fn answer_local_ivr(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        caller_key: &str,
        caller_leg: &CallLeg,
        session: &SdpSession,
        content_type: &str,
        pinned: bool,
    ) -> Vec<Outbound> {
        let media_count = session.media.len();
        let relay = match if pinned {
            RtpRelay::bind_pinned_streams(self.media_bind_ip, media_count).await
        } else {
            RtpRelay::bind_streams(self.media_bind_ip, media_count).await
        } {
            Ok(relay) => {
                let relay = Arc::new(relay);
                self.attach_relay_capture(&relay, call_id);
                relay
            }
            Err(error) => {
                warn!(%error, %call_id, "failed to bind RTP relay for local IVR");
                let mut resp = response_to(msg, 500, "Server Internal Error");
                resp.set_header("Server", "Rusterisk/0.1");
                return vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }];
            }
        };
        let mut crypto_overrides = Vec::with_capacity(media_count);
        for (index, media) in session.media.iter().enumerate() {
            match &media.crypto {
                Some(attr) => {
                    if let Err(error) = relay.set_srtp_at(index, Some(attr), None) {
                        warn!(%call_id, error = %error, "failed to configure IVR SRTP");
                        return self.reject(msg, peer, 500, "Server Internal Error");
                    }
                    crypto_overrides.push(None::<CryptoAttribute>);
                }
                None => {
                    let _ = relay.set_srtp_at(index, None, None);
                    crypto_overrides.push(None);
                }
            }
        }
        let mut relay_addrs = Vec::with_capacity(media_count);
        for index in 0..media_count {
            match relay.caller_addr_at(index, self.advertise_ip) {
                Ok(addr) => relay_addrs.push(addr),
                Err(_) => return self.reject(msg, peer, 500, "Server Internal Error"),
            }
        }
        let format_overrides: Vec<Option<Vec<CodecFormat>>> = vec![None; media_count];
        let Some(answer_sdp) = session.rewrite_streams_with_formats(
            self.advertise_ip,
            &relay_addrs,
            &crypto_overrides,
            &format_overrides,
        ) else {
            return self.reject(msg, peer, 500, "Server Internal Error");
        };
        for endpoint in session.media_endpoints().unwrap_or_default() {
            relay.set_peer_at(endpoint.index, true, endpoint.addr);
        }
        if let Some(mut leg) = self.dialogs.get_mut(caller_key) {
            leg.relay = Some(relay.clone());
            let _ = leg.dialog.uas_transition(UasEvent::SendSuccess);
        }
        self.emit_dialog(caller_key);
        let audio_payload = session
            .media
            .first()
            .filter(|media| media.kind == "audio")
            .and_then(|media| negotiation::choose_codec(&media.codec_formats()));
        if let (Some(ivr), Some(payload)) = (&caller_leg.local_ivr, audio_payload) {
            let mut active = ivr.clone();
            active.payload = Some(payload);
            Self::play_ivr_prompt(caller_leg, &relay, &active.menu.greeting, payload);
            if let Some(mut leg) = self.dialogs.get_mut(caller_key) {
                leg.local_ivr = Some(active);
            }
        }
        let files = caller_leg.local_playback.clone().unwrap_or_default();
        let clips = self.load_playback_clips(&files, call_id);
        if !clips.is_empty() {
            if let Some(payload) = audio_payload {
                let source = Playlist::new(clips, false).play();
                if let Some(handle) = relay.play_at(0, true, source, payload) {
                    if let Ok(mut handles) = caller_leg.playback_handles.lock() {
                        handles.push(handle);
                    }
                }
            }
        }
        if let Some(payload) = audio_payload {
            self.start_recording(
                call_id,
                caller_leg.record_file.as_deref(),
                &relay,
                payload,
                payload,
            );
        }
        if let (Some(ai), Some(payload)) = (&caller_leg.local_ai, audio_payload) {
            self.start_ai_session(
                call_id,
                caller_key,
                ai,
                &relay,
                payload,
                caller_leg.playback_handles.clone(),
            )
            .await;
        }
        self.begin_voicemail_answer(call_id, &relay, audio_payload, &caller_leg.playback_handles);
        if pinned && self.voicemail_sessions.contains_key(call_id) {
            self.registry
                .set_call_state(call_id.to_string(), CallState::Established);
        }
        let mut resp = dialog_response(msg, 200, "OK", &caller_leg.dialog.local_tag);
        resp.set_header("Contact", &b2bua_contact(self.bind_addr));
        resp.set_header("Server", "Rusterisk/0.1");
        resp.set_header("Content-Type", content_type);
        let answer_len = answer_sdp.len();
        resp.body = answer_sdp;
        resp.set_header("Content-Length", &answer_len.to_string());
        apply_nat_to_responses(vec![Outbound {
            bytes: resp.into_bytes(),
            addr: peer,
        }])
    }

    fn find_caller_key(&self, call_id: &str) -> Option<String> {
        let prefix = format!("{call_id};");
        self.dialogs
            .iter()
            .find(|entry| {
                entry.key().starts_with(&prefix) && entry.value().dialog.role == DialogRole::Uas
            })
            .map(|entry| entry.key().clone())
    }

    fn find_callee_keys(&self, call_id: &str) -> Vec<String> {
        let prefix = format!("{call_id};");
        self.dialogs
            .iter()
            .filter(|entry| {
                entry.key().starts_with(&prefix) && entry.value().dialog.role == DialogRole::Uac
            })
            .map(|entry| entry.key().clone())
            .collect()
    }

    fn find_leg_by_remote_tag(&self, call_id: &str, remote_tag: &str) -> Option<String> {
        let prefix = format!("{call_id};");
        for entry in self.dialogs.iter() {
            if entry.key().starts_with(&prefix)
                && entry.value().dialog.remote_tag.as_deref() == Some(remote_tag)
            {
                return Some(entry.key().clone());
            }
        }
        None
    }

    fn resolve_leg_key(
        &self,
        call_id: &str,
        from_tag: Option<&str>,
        to_tag: Option<&str>,
    ) -> Option<String> {
        if let Some(tag) = to_tag {
            let key = dialog_key(call_id, tag);
            if self.dialogs.contains_key(&key) {
                return Some(key);
            }
        }
        if let Some(tag) = from_tag {
            let key = dialog_key(call_id, tag);
            if self.dialogs.contains_key(&key) {
                return Some(key);
            }
            return self.find_leg_by_remote_tag(call_id, tag);
        }
        None
    }

    fn invite_is_in_dialog(&self, msg: &SipMessage) -> bool {
        msg.header("Call-ID").is_some_and(|call_id| {
            let from_tag = msg.header("From").and_then(extract_tag);
            let to_tag = msg.header("To").and_then(extract_tag);
            self.resolve_leg_key(call_id, from_tag.as_deref(), to_tag.as_deref())
                .is_some()
        })
    }

    fn license_rejection(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        active: usize,
    ) -> Option<Vec<Outbound>> {
        let license = self.license.as_ref()?;
        match license.check_new_call(SystemTime::now(), active) {
            Ok(_) => None,
            Err(LicenseBlock::Expired(reason)) => {
                warn!(%reason, "new call rejected: license is not valid");
                let mut resp = response_to(msg, 403, "Forbidden");
                resp.set_header("Server", "Rusterisk/0.1");
                Some(vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }])
            }
            Err(LicenseBlock::LimitExceeded { limit, active }) => {
                warn!(
                    limit,
                    active, "new call rejected: license concurrent call limit reached"
                );
                let mut resp = response_to(msg, 503, "Service Unavailable");
                resp.set_header("Server", "Rusterisk/0.1");
                resp.set_header("Retry-After", "1");
                Some(vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }])
            }
        }
    }

    fn drain_rejection(&self, msg: &SipMessage, peer: SocketAddr) -> Option<Vec<Outbound>> {
        if !self.is_draining() || msg.method() != Some(&Method::Invite) {
            return None;
        }
        if self.invite_is_in_dialog(msg) {
            return None;
        }
        let mut resp = response_to(msg, 503, "Service Unavailable");
        resp.set_header("Server", "Rusterisk/0.1");
        resp.set_header("Retry-After", "1");
        Some(vec![Outbound {
            bytes: resp.into_bytes(),
            addr: peer,
        }])
    }

    fn is_looped_request(&self, msg: &SipMessage) -> bool {
        let own = self.bind_addr.to_string();
        msg.header_all("Via").iter().any(|via| via.contains(&own))
    }

    fn pop_own_route(&self, msg: &mut SipMessage) {
        let Some(index) = msg
            .headers
            .iter()
            .position(|header| header.name.eq_ignore_ascii_case("Route"))
        else {
            return;
        };
        let own = self.bind_addr.to_string();
        let value = msg.headers[index].value.clone();
        let mut routes: Vec<String> = value
            .split(',')
            .map(|route| route.trim().to_string())
            .filter(|route| !route.is_empty())
            .collect();
        if routes.first().is_some_and(|first| first.contains(&own)) {
            routes.remove(0);
            if routes.is_empty() {
                msg.headers.remove(index);
            } else {
                msg.headers[index].value = routes.join(", ");
            }
        }
    }

    fn forward_request_to_peer(&self, msg: &SipMessage, peer_leg: &CallLeg) -> Outbound {
        let mut fwd = msg.clone();
        self.pop_own_route(&mut fwd);
        fwd.set_header("Max-Forwards", &decremented_max_forwards(msg));
        if let Some(from_hdr) = msg.header("From") {
            fwd.set_header("From", &replace_tag(from_hdr, &peer_leg.dialog.local_tag));
        }
        if let Some(to_hdr) = msg.header("To") {
            let remote_tag = peer_leg
                .dialog
                .remote_tag
                .clone()
                .unwrap_or_else(|| extract_tag(to_hdr).unwrap_or_default());
            if !remote_tag.is_empty() {
                fwd.set_header("To", &replace_tag(to_hdr, &remote_tag));
            }
        }
        Outbound {
            bytes: fwd.into_bytes(),
            addr: peer_leg.remote_addr,
        }
    }

    fn forward_response_to_peer(&self, msg: &SipMessage, peer_leg: &CallLeg) -> Outbound {
        let mut fwd = msg.clone();
        strip_top(&mut fwd, "Via");
        if let Some(from_hdr) = msg.header("From") {
            let remote_tag = peer_leg
                .dialog
                .remote_tag
                .clone()
                .unwrap_or_else(|| extract_tag(from_hdr).unwrap_or_default());
            if !remote_tag.is_empty() {
                fwd.set_header("From", &replace_tag(from_hdr, &remote_tag));
            }
        }
        if let Some(to_hdr) = msg.header("To") {
            fwd.set_header("To", &replace_tag(to_hdr, &peer_leg.dialog.local_tag));
        }
        if fwd.header("Contact").is_some() {
            fwd.set_header("Contact", &b2bua_contact(self.bind_addr));
        }
        Outbound {
            bytes: fwd.into_bytes(),
            addr: peer_leg.remote_addr,
        }
    }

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

    fn insert_dialog(&self, key: String, leg: CallLeg) {
        self.dialogs.insert(key.clone(), leg);
        self.emit_dialog(&key);
    }

    fn remove_dialog(&self, key: &str) -> Option<(String, CallLeg)> {
        let removed = self.dialogs.remove(key);
        if let Some((_, leg)) = &removed {
            if let Some(mut accounting) = self.carrier_accounting() {
                accounting.end(key, Instant::now());
            }
            self.registry.send_event(Event::DialogRemoved {
                call_id: leg.dialog.call_id.clone(),
                local_tag: leg.dialog.local_tag.clone(),
            });
        }
        removed
    }

    pub fn with_restored_dialogs(mut self, records: Vec<DialogRecord>) -> Self {
        for record in records {
            let Ok(remote_addr) = record.remote_addr.parse::<SocketAddr>() else {
                warn!(
                    call_id = %record.call_id,
                    remote_addr = %record.remote_addr,
                    "skipping restored dialog with invalid remote_addr"
                );
                continue;
            };
            let mut dialog = match record.role {
                DialogRole::Uac => Dialog::new_uac(
                    record.call_id.clone(),
                    record.local_tag.clone(),
                    record.local_cseq,
                ),
                DialogRole::Uas => Dialog::new_uas(
                    record.call_id.clone(),
                    record.remote_tag.clone().unwrap_or_default(),
                    record.remote_cseq.unwrap_or(0),
                    record.local_tag.clone(),
                ),
            };
            dialog.remote_tag = record.remote_tag.clone();
            dialog.state = record.state;
            dialog.local_cseq = record.local_cseq;
            dialog.remote_cseq = record.remote_cseq;
            dialog.target = record.target.clone();
            let key = dialog_key(&record.call_id, &record.local_tag);
            self.dialogs.insert(
                key,
                CallLeg {
                    dialog,
                    remote_addr,
                    relay: None,
                    peer_key: record.peer_key,
                    invite_request: None,
                    codecs: Vec::new(),
                    route_target: record.route_target,
                    local_playback: None,
                    local_ivr: None,
                    record_file: record.record_file,
                    queue: None,
                    local_ai: None,
                    ai_session: None,
                    transfer_pending: false,
                    playback_handles: empty_playback_handles(),
                },
            );
        }
        self
    }

    fn transition_uas(&self, key: &str, event: UasEvent) -> Option<CallState> {
        let state = {
            let mut leg = self.dialogs.get_mut(key)?;
            leg.dialog.uas_transition(event).ok()
        };
        if state.is_some() {
            self.emit_dialog(key);
        }
        state
    }

    fn transition_uac(&self, key: &str, event: UacEvent) -> Option<CallState> {
        let state = {
            let mut leg = self.dialogs.get_mut(key)?;
            leg.dialog.uac_transition(event).ok()
        };
        if state.is_some() {
            self.emit_dialog(key);
        }
        state
    }

    /// Handle one inbound datagram and produce zero or more outbound datagrams.
    /// Never panics on malformed input.
    pub fn handle(&self, bytes: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        self.handle_transport(bytes, peer, Transport::Udp)
    }

    pub fn handle_transport(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<Outbound> {
        apply_nat_to_responses(
            self.handle_transport_inner_checked(bytes, peer, transport, true, None),
        )
    }

    pub(crate) fn handle_wholesale_udp(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        hops: VecDeque<WholesaleHop>,
        admission: WholesaleAdmission<'_>,
    ) -> Vec<Outbound> {
        apply_nat_to_responses(self.handle_transport_inner_checked(
            bytes,
            peer,
            Transport::Udp,
            true,
            Some((hops, admission)),
        ))
    }

    fn check_security_request(
        &self,
        msg: &SipMessage,
        method: &Method,
        peer: SocketAddr,
    ) -> Option<Vec<Outbound>> {
        let security = self.security.as_ref()?;
        let endpoint = match method {
            Method::Register => msg.header("To").and_then(uri_user),
            Method::Invite => msg.header("From").and_then(uri_user),
            _ => None,
        };
        match security.check_request(peer.ip(), endpoint.as_deref(), Instant::now()) {
            RequestDecision::Allow => None,
            RequestDecision::Deny {
                status,
                reason,
                retry_after_secs,
                event,
            } => {
                warn!(target: "rusterisk::security", "{}", event.log_line());
                if *method == Method::Ack {
                    return Some(Vec::new());
                }
                let mut resp = response_to(msg, status, reason);
                resp.set_header("Server", "Rusterisk/0.1");
                if let Some(secs) = retry_after_secs {
                    resp.set_header("Retry-After", &secs.to_string());
                }
                Some(vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }])
            }
        }
    }

    fn handle_transport_inner_checked(
        &self,
        bytes: &[u8],
        peer: SocketAddr,
        transport: Transport,
        check_security: bool,
        wholesale: Option<(VecDeque<WholesaleHop>, WholesaleAdmission<'_>)>,
    ) -> Vec<Outbound> {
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
        if check_security {
            if let Some(out) = self.check_security_request(&msg, method, peer) {
                return out;
            }
        }
        if let Some(out) = self.drain_rejection(&msg, peer) {
            return out;
        }
        if self.is_looped_request(&msg) {
            if *method == Method::Ack {
                return Vec::new();
            }
            return self.reject(&msg, peer, 482, "Loop Detected");
        }
        if max_forwards(&msg) == 0 {
            if *method == Method::Ack {
                return Vec::new();
            }
            return self.reject(&msg, peer, 483, "Too Many Hops");
        }

        match method {
            Method::Register => self.handle_register(&msg, peer, transport),
            Method::Options => {
                let mut resp = response_to(&msg, 200, "OK");
                resp.set_header(
                    "Allow",
                    "INVITE, ACK, BYE, CANCEL, OPTIONS, REGISTER, INFO, UPDATE, PRACK, REFER, SUBSCRIBE, NOTIFY",
                );
                resp.set_header("Server", "Rusterisk/0.1");
                vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }]
            }
            Method::Invite => {
                if self.invite_is_in_dialog(&msg) {
                    self.handle_in_dialog_request(&msg, peer)
                } else {
                    self.handle_invite(&msg, peer, transport, wholesale)
                }
            }
            Method::Ack
            | Method::Bye
            | Method::Cancel
            | Method::Refer
            | Method::Info
            | Method::Update
            | Method::Prack => self.handle_in_dialog_request(&msg, peer),
            Method::Subscribe => self.handle_subscribe(&msg, peer),
            _ => self.reject(&msg, peer, 501, "Not Implemented"),
        }
    }

    fn handle_register(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<Outbound> {
        let Some(to) = msg.header("To") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(aor) = uri_user(to) else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let auths = self.auths_for_aor_or_peer(&aor, peer, transport);
        if let Err(challenge) = self.check_endpoint_auth(msg, peer, &auths) {
            return challenge;
        }

        let contacts: Vec<String> = msg
            .header_all("Contact")
            .into_iter()
            .map(str::to_owned)
            .collect();
        let header_expires = msg
            .header("Expires")
            .and_then(|value| value.trim().parse::<u32>().ok());
        let default_expires = header_expires.unwrap_or(DEFAULT_EXPIRES);

        let mut resp = response_to(msg, 200, "OK");
        resp.set_header("Server", "Rusterisk/0.1");

        if contacts.is_empty() {
            if default_expires == 0 {
                self.registry.unregister(&aor);
                resp.set_header("Expires", "0");
                debug!(aor = %aor, "endpoint unregistered");
            } else {
                resp.set_header("Expires", &default_expires.to_string());
            }
            return vec![Outbound {
                bytes: resp.into_bytes(),
                addr: peer,
            }];
        }

        let mut any_active = false;
        let mut any_deactivated = false;
        let mut first_active_expires = None;
        for contact in contacts {
            let contact_expires = parameter(&contact, "expires")
                .and_then(|value| value.trim().parse::<u32>().ok())
                .unwrap_or(default_expires);
            if contact_expires == 0 {
                self.registry.unregister_contact(&aor, &contact);
                any_deactivated = true;
                continue;
            }
            any_active = true;
            let endpoint = ContactBinding {
                aor: aor.clone(),
                contact: contact.clone(),
                transport,
                source: peer,
                expires: contact_expires,
                registered_at: std::time::SystemTime::now(),
            };
            if let Err(e) = self.registry.register(endpoint) {
                warn!(error = %e, aor = %aor, "register failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
            let echoed = if parameter(&contact, "expires").is_some() {
                contact
            } else {
                format!("{contact};expires={contact_expires}")
            };
            resp.add_header("Contact", &echoed);
            if first_active_expires.is_none() {
                first_active_expires = Some(contact_expires);
            }
            debug!(aor = %aor, expires = contact_expires, "endpoint registered");
        }

        if !any_active && any_deactivated {
            resp.set_header("Expires", "0");
        } else if any_active {
            let response_expires = match header_expires {
                Some(value) if value > 0 => value,
                _ => first_active_expires.unwrap_or(DEFAULT_EXPIRES),
            };
            resp.set_header("Expires", &response_expires.to_string());
        } else {
            resp.set_header("Expires", "0");
        }

        vec![Outbound {
            bytes: resp.into_bytes(),
            addr: peer,
        }]
    }

    fn handle_invite(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        transport: Transport,
        wholesale: Option<(VecDeque<WholesaleHop>, WholesaleAdmission<'_>)>,
    ) -> Vec<Outbound> {
        let (mut wholesale, gate) = match wholesale {
            Some((hops, gate)) => (Some(hops), gate),
            None => (None, WholesaleAdmission::Ungated),
        };
        let Some(call_id) = msg.header("Call-ID") else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(request_uri) = msg.request_uri() else {
            return self.reject(msg, peer, 400, "Bad Request");
        };
        let Some(target) = uri_user(request_uri) else {
            return self.reject(msg, peer, 484, "Address Incomplete");
        };
        let pending_webhook = self.pending_routes.remove(call_id).map(|(_, route)| route);

        let prepaid_reference = match &gate {
            WholesaleAdmission::Reserved(reference) => Some(*reference),
            _ => None,
        };
        if prepaid_reference.is_none() {
            let caller_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
            let auths = self.auths_for_aor_or_peer(&caller_aor, peer, transport);
            if let Err(challenge) = self.check_endpoint_auth(msg, peer, &auths) {
                return challenge;
            }
        }
        let admission = self.lock_admission();
        if self.license.is_some() {
            let active =
                self.admission_active_calls(admission.as_ref().map(|guard| guard.as_slice()));
            if let Some(out) = self.license_rejection(msg, peer, active) {
                return out;
            }
        }

        let mut tenant_admission = self
            .tenant_admission
            .as_ref()
            .map(|state| state.lock().unwrap_or_else(|error| error.into_inner()));
        if self.require_account_auth && self.find_caller_key(call_id).is_some() {
            return self.reject(msg, peer, 482, "Loop Detected");
        }
        if let Some(limits) = tenant_admission.as_mut() {
            let active = if limits.config.max_concurrent.is_some() {
                self.dialogs
                    .iter()
                    .filter(|leg| {
                        leg.dialog.role == DialogRole::Uas
                            && leg.dialog.state != CallState::Terminated
                    })
                    .count()
            } else {
                0
            };
            if let Err(limit) = limits.check(active, prepaid_reference.is_none(), Instant::now()) {
                debug!(?limit, "tenant INVITE limit reached");
                let mut response = response_to(msg, 503, "Service Unavailable");
                response.set_header("Retry-After", "1");
                return vec![Outbound {
                    bytes: response.into_bytes(),
                    addr: peer,
                }];
            }
        }
        if self.tenant_mailboxes.contains(&target) {
            return self.route_voicemail_invite(msg, peer, call_id, &target, &target);
        }

        // Check for Replaces header (RFC 3891) - call pickup
        if let Some(replaces) = msg.header("Replaces") {
            return self.handle_replaces_invite(msg, peer, call_id, replaces);
        }

        if pending_webhook.is_none() {
            if let Some(menu) = self
                .ivr
                .as_ref()
                .and_then(|ivr| ivr.route(&self.dialplan_context(msg, peer, transport), &target))
            {
                return self.handle_local_invite(
                    msg,
                    peer,
                    call_id,
                    &target,
                    Vec::new(),
                    None,
                    None,
                    Some(menu),
                );
            }
        }
        let route = match pending_webhook {
            Some(route) => Ok(route),
            None => self.dialplan_route(msg, &target, peer, transport),
        };
        let (route_target, record_file, queue_info) = match route {
            Ok(DialplanRoute::Direct) => (target.clone(), None, None),
            Ok(DialplanRoute::Dial {
                destination,
                record,
            }) => (destination, record, None),
            Ok(DialplanRoute::Queue { queue, record }) => {
                let Some((extension, info)) = self.prepare_queue_call(&target, &queue, msg) else {
                    return self.reject(msg, peer, 503, "Service Unavailable");
                };
                (extension, record, Some(info))
            }
            Ok(DialplanRoute::Local { playback, record }) => {
                return self.handle_local_invite(
                    msg, peer, call_id, &target, playback, record, None, None,
                );
            }
            Ok(DialplanRoute::Voicemail { mailbox }) => {
                return self.route_voicemail_invite(msg, peer, call_id, &target, &mailbox);
            }
            Ok(DialplanRoute::Ai {
                greeting,
                listen,
                language,
                voice,
                transfer,
                transfer_on,
                record,
            }) => {
                return self.handle_local_invite(
                    msg,
                    peer,
                    call_id,
                    &target,
                    Vec::new(),
                    record,
                    Some(AiInvocation {
                        greeting,
                        listen,
                        language,
                        voice,
                        transfer,
                        transfer_on,
                    }),
                    None,
                );
            }
            Ok(DialplanRoute::Reject { code, reason }) => {
                return self.reject(msg, peer, code, &reason);
            }
            Err((code, reason)) => return self.reject(msg, peer, code, reason),
        };

        let callees = match self.registry.lookup_all(&route_target) {
            Ok(mut list) if !list.is_empty() => {
                if self.require_account_auth {
                    list.truncate(1);
                }
                Some(list)
            }
            Ok(_) | Err(pbx_core::CoreError::EndpointNotFound(_)) => None,
            Err(e) => {
                if let Some(info) = &queue_info {
                    self.release_queue_call(info, true);
                }
                warn!(error = %e, "callee lookup failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
        };
        let inbound_trunk = self.inbound_trunk(peer, transport);
        let have_ranked_routes = wholesale.as_ref().is_some_and(|hops| !hops.is_empty());
        let mut hop = None;
        let mut ranked_tag = None;
        let outbound_trunk = if callees.is_none() && queue_info.is_none() {
            match wholesale.as_mut() {
                Some(hops) => {
                    let tag = new_local_tag();
                    let key = (!matches!(&gate, WholesaleAdmission::Check(_)))
                        .then(|| dialog_key(call_id, &tag));
                    hop = self.next_wholesale_hop(hops, key.as_deref());
                    ranked_tag = Some(tag);
                    hop.as_ref().map(WholesaleHop::trunk)
                }
                None => self.outbound_trunk(&route_target),
            }
        } else {
            None
        };
        if callees.is_none() && outbound_trunk.is_none() {
            if let Some(info) = &queue_info {
                self.release_queue_call(info, true);
                debug!(target = %route_target, "queue agent not registered");
                return self.reject(msg, peer, 503, "Service Unavailable");
            }
            if have_ranked_routes {
                return self.reject(msg, peer, 503, "Service Unavailable");
            }
            debug!(target = %route_target, "callee not registered and no trunk route");
            return self.reject(msg, peer, 404, "Not Found");
        }
        if let (Some(_), WholesaleAdmission::Check(required)) = (&hop, gate) {
            *required = true;
            return Vec::new();
        }
        let active_trunk = outbound_trunk.as_ref().or(inbound_trunk.as_ref());
        if let Some(trunk) = active_trunk.filter(|_| hop.is_none()) {
            if let Err(error) = self.trunk_limits.reserve(trunk, call_id, Instant::now()) {
                let mut resp = response_to(msg, 503, "Service Unavailable");
                resp.set_header("Server", "Rusterisk/0.1");
                if matches!(error, TrunkLimitError::CpsLimit) {
                    resp.set_header("Retry-After", "1");
                }
                return vec![Outbound {
                    bytes: resp.into_bytes(),
                    addr: peer,
                }];
            }
        }

        let from_tag = msg.header("From").and_then(extract_tag).unwrap_or_default();
        let remote_cseq = msg
            .header("CSeq")
            .and_then(|c| c.split_whitespace().next())
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(1);

        let caller_tag = new_local_tag();
        let caller_key = dialog_key(call_id, &caller_tag);
        let branch_count = callees.as_ref().map_or(1, Vec::len);
        let callee_tags: Vec<String> = (0..branch_count)
            .map(|_| ranked_tag.take().unwrap_or_else(new_local_tag))
            .collect();
        let first_callee_peer = callee_tags
            .first()
            .map(|tag| dialog_key(call_id, tag))
            .unwrap_or_default();

        // Caller-facing leg (we are UAS toward the caller).
        let mut uas_dialog = Dialog::new_uas(
            call_id.to_string(),
            from_tag.clone(),
            remote_cseq,
            caller_tag.clone(),
        );
        if let Some(body) = msg
            .header("Content-Type")
            .filter(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .map(|_| String::from_utf8_lossy(&msg.body).to_string())
        {
            uas_dialog.remote_sdp = Some(body);
        }
        for rr in msg.header_all("Record-Route") {
            uas_dialog.route_set.push(rr.to_string());
        }

        self.insert_dialog(
            caller_key.clone(),
            CallLeg {
                dialog: uas_dialog,
                remote_addr: peer,
                relay: None,
                peer_key: first_callee_peer,
                invite_request: None,
                codecs: Vec::new(),
                route_target: Some(route_target.clone()),
                local_playback: None,
                local_ivr: None,
                record_file: record_file.clone(),
                queue: None,
                local_ai: None,
                ai_session: None,
                transfer_pending: false,
                playback_handles: empty_playback_handles(),
            },
        );

        let trying = dialog_response(msg, 100, "Trying", &caller_tag);
        let _ = self.transition_uas(&caller_key, UasEvent::SendProvisional(100));
        debug!(call_id = %call_id, from = %peer, "invite received, sending 100 Trying");

        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let mut session = CallSession::new(call_id.to_string(), from_aor, target.clone());
        if let Some(reference) = prepaid_reference.filter(|_| hop.is_some()) {
            session.id = reference;
        }
        self.registry.create_call(session);
        self.registry
            .set_call_state(call_id.to_string(), CallState::Trying);

        let mut out = Vec::new();
        if let Some(callees) = &callees {
            for (callee, callee_tag) in callees.iter().zip(callee_tags.iter()) {
                let callee_key = dialog_key(call_id, callee_tag);
                let mut uac_dialog = Dialog::new_uac(call_id.to_string(), callee_tag.clone(), 1);
                uac_dialog.target = Some(request_uri.to_string());
                let mut fwd = self.build_forward_invite(msg, callee_tag, callee.transport);
                if route_target != target {
                    rewrite_request_user(&mut fwd, &route_target);
                }
                self.insert_dialog(
                    callee_key.clone(),
                    CallLeg {
                        dialog: uac_dialog,
                        remote_addr: callee.source,
                        relay: None,
                        peer_key: caller_key.clone(),
                        invite_request: Some(fwd.clone()),
                        codecs: Vec::new(),
                        route_target: None,
                        local_playback: None,
                        local_ivr: None,
                        record_file: None,
                        queue: queue_info.clone(),
                        local_ai: None,
                        ai_session: None,
                        transfer_pending: false,
                        playback_handles: empty_playback_handles(),
                    },
                );
                out.push(Outbound {
                    bytes: fwd.into_bytes(),
                    addr: callee.source,
                });
            }
        } else if let Some(trunk) = &outbound_trunk {
            let Some(first_target) = trunk.targets.first().copied() else {
                self.trunk_limits.release_call(call_id);
                return self.reject(msg, peer, 503, "Service Unavailable");
            };
            let Some(callee_tag) = callee_tags.first() else {
                self.trunk_limits.release_call(call_id);
                return self.reject(msg, peer, 500, "Server Internal Error");
            };
            let callee_key = dialog_key(call_id, callee_tag);
            let number = hop
                .as_ref()
                .map_or(route_target.as_str(), |hop| hop.number.as_str());
            let mut fwd = self.build_trunk_invite(msg, number, trunk, callee_tag, first_target);
            if let Some(hop) = &hop {
                hop.edit(&mut fwd);
            }
            let mut uac_dialog = Dialog::new_uac(call_id.to_string(), callee_tag.clone(), 1);
            uac_dialog.target = fwd.request_uri().map(str::to_owned);
            self.insert_dialog(
                callee_key.clone(),
                CallLeg {
                    dialog: uac_dialog,
                    remote_addr: first_target,
                    relay: None,
                    peer_key: caller_key.clone(),
                    invite_request: Some(fwd.clone()),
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
            let wholesale = wholesale.unwrap_or_default();
            if trunk.targets.len() > 1 || !wholesale.is_empty() {
                let mut original_invite = msg.clone();
                if route_target != target {
                    rewrite_request_user(&mut original_invite, &route_target);
                }
                self.trunk_routes.insert(
                    call_id.to_string(),
                    PendingTrunkRoute {
                        trunk: trunk.clone(),
                        targets: trunk.targets[1..].to_vec(),
                        original_invite,
                        wholesale,
                    },
                );
            }
            out.push(Outbound {
                bytes: fwd.into_bytes(),
                addr: first_target,
            });
        }
        out.push(Outbound {
            bytes: trying.into_bytes(),
            addr: peer,
        });
        out
    }

    fn handle_local_invite(
        &self,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        target: &str,
        playback: Vec<String>,
        record: Option<String>,
        ai: Option<AiInvocation>,
        ivr: Option<Arc<PreparedMenu>>,
    ) -> Vec<Outbound> {
        let has_offer = msg
            .header("Content-Type")
            .is_some_and(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            && !msg.body.is_empty();
        if !has_offer {
            return self.reject(msg, peer, 488, "Not Acceptable Here");
        }
        let from_tag = msg.header("From").and_then(extract_tag).unwrap_or_default();
        let remote_cseq = msg
            .header("CSeq")
            .and_then(|c| c.split_whitespace().next())
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(1);
        let caller_tag = new_local_tag();
        let caller_key = dialog_key(call_id, &caller_tag);
        let mut uas_dialog = Dialog::new_uas(
            call_id.to_string(),
            from_tag,
            remote_cseq,
            caller_tag.clone(),
        );
        if let Some(body) = msg
            .header("Content-Type")
            .filter(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
            .map(|_| String::from_utf8_lossy(&msg.body).to_string())
        {
            uas_dialog.remote_sdp = Some(body);
        }
        for rr in msg.header_all("Record-Route") {
            uas_dialog.route_set.push(rr.to_string());
        }
        self.insert_dialog(
            caller_key.clone(),
            CallLeg {
                dialog: uas_dialog,
                remote_addr: peer,
                relay: None,
                peer_key: String::new(),
                invite_request: None,
                codecs: Vec::new(),
                route_target: None,
                local_playback: Some(playback),
                local_ivr: ivr.map(|menu| LocalIvr {
                    menu,
                    payload: None,
                }),
                record_file: record,
                queue: None,
                local_ai: ai,
                ai_session: None,
                transfer_pending: false,
                playback_handles: empty_playback_handles(),
            },
        );
        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let session = CallSession::new(call_id.to_string(), from_aor, target.to_string());
        self.registry.create_call(session);
        self.registry
            .set_call_state(call_id.to_string(), CallState::Trying);
        let trying = dialog_response(msg, 100, "Trying", &caller_tag);
        let _ = self.transition_uas(&caller_key, UasEvent::SendProvisional(100));
        debug!(call_id = %call_id, from = %peer, "dialplan local IVR, sending 100 Trying");
        vec![Outbound {
            bytes: trying.into_bytes(),
            addr: peer,
        }]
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

        let other_key = target_leg.peer_key.clone();
        if !other_key.is_empty() {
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
            }
            self.remove_dialog(&other_key);
        }

        self.remove_dialog(&target_key);
        self.trunk_routes.remove(&replaces_call_id);
        self.trunk_limits.release_call(&replaces_call_id);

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

        let caller_tag = new_local_tag();
        let callee_tag = new_local_tag();
        let caller_key = dialog_key(call_id, &caller_tag);
        let callee_key = dialog_key(call_id, &callee_tag);
        let mut uas_dialog = Dialog::new_uas(
            call_id.to_string(),
            from_tag_new.clone(),
            remote_cseq,
            caller_tag.clone(),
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

        self.insert_dialog(
            caller_key.clone(),
            CallLeg {
                dialog: uas_dialog,
                remote_addr: peer,
                relay: None,
                peer_key: callee_key.clone(),
                invite_request: None,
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

        let trying = dialog_response(msg, 100, "Trying", &caller_tag);
        debug!(call_id = %call_id, from = %peer, "replaces invite received, sending 100 Trying");

        let from_aor = msg.header("From").and_then(uri_user).unwrap_or_default();
        let session = CallSession::new(call_id.to_string(), from_aor, target.clone());
        self.registry.create_call(session);
        self.registry
            .set_call_state(call_id.to_string(), CallState::Trying);

        let uac_dialog = Dialog::new_uac(call_id.to_string(), callee_tag.clone(), 1);

        self.insert_dialog(
            callee_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: callee.source,
                relay: None,
                peer_key: caller_key.clone(),
                invite_request: None,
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

        let mut fwd = msg.clone();
        strip_authorization(&mut fwd);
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
        if let Some(from_hdr) = msg.header("From") {
            fwd.set_header("From", &replace_tag(from_hdr, &callee_tag));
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

    fn handle_response(&self, msg: &SipMessage, peer: SocketAddr) -> Vec<Outbound> {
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
        if let Some(out) = self.handle_pending_control_response(
            msg,
            peer,
            call_id,
            status_code,
            cseq_method,
            from_tag.as_deref(),
            to_tag.as_deref(),
        ) {
            return out;
        }

        // Responses echo the From tag of the request we sent, which is the
        // local tag of the leg that originated the transaction (UAC leg).
        let mut source_key = None;
        for tag in [from_tag.as_deref(), to_tag.as_deref()]
            .into_iter()
            .flatten()
        {
            let key = dialog_key(call_id, tag);
            if let Some(leg) = self.dialogs.get(&key) {
                if leg.dialog.role == DialogRole::Uac {
                    source_key = Some(key);
                    break;
                }
            }
        }
        let Some(source_key) = source_key else {
            trace!(call_id = %call_id, ?from_tag, ?to_tag, "no UAC dialog for response");
            return Vec::new();
        };
        let Some(source_leg) = self.dialogs.get(&source_key).map(|leg| leg.clone()) else {
            return Vec::new();
        };
        if source_leg.remote_addr != peer {
            trace!(
                call_id = %call_id,
                expected = %source_leg.remote_addr,
                got = %peer,
                "response from unexpected source; ignoring"
            );
            return Vec::new();
        }
        if let Some(out) = self.handle_control_call_response(
            msg,
            peer,
            call_id,
            status_code,
            cseq_method,
            &source_key,
        ) {
            return out;
        }
        if let Some(out) = self.handle_transfer_response(
            &source_key,
            &source_leg,
            msg,
            peer,
            call_id,
            status_code,
            cseq_method,
            to_tag.as_deref(),
        ) {
            return out;
        }

        if let Some(num) = cseq_num {
            if let Err(e) = source_leg
                .dialog
                .validate_cseq(cseq_method.unwrap_or(""), num)
            {
                trace!(call_id = %call_id, error = %e, "CSeq validation failed");
                return Vec::new();
            }
        }

        if let Some(info) = source_leg.queue.clone() {
            let initial_invite =
                cseq_method == Some("INVITE") && source_leg.dialog.state != CallState::Established;
            if initial_invite {
                if (200..300).contains(&status_code) {
                    self.queue_agent_answered(&info);
                } else if status_code >= 300 {
                    self.release_queue_call(&info, false);
                }
            }
        }

        let peer_key = source_leg.peer_key.clone();
        let Some(peer_leg) = self.dialogs.get(&peer_key).map(|leg| leg.clone()) else {
            return Vec::new();
        };

        if status_code >= 200 && cseq_method == Some("INVITE") {
            if let Some(mut accounting) = self.carrier_accounting() {
                accounting.final_response(&source_key, status_code, Instant::now());
            }
        }

        if status_code >= 300 {
            let ranked = self
                .trunk_routes
                .get(call_id)
                .is_some_and(|pending| !pending.wholesale.is_empty());
            let failover = if !ranked || (500..600).contains(&status_code) {
                self.try_trunk_failover(call_id, &source_key, &peer_key)
            } else {
                None
            };
            if let Some(out) = failover {
                debug!(
                    call_id = %call_id,
                    status = status_code,
                    "trunk target failed, trying next target"
                );
                return out;
            }
        }

        let uac_event = if status_code < 200 {
            UacEvent::Provisional(status_code)
        } else if status_code < 300 {
            UacEvent::Success
        } else {
            UacEvent::ErrorResponse(status_code)
        };
        let new_state = {
            let Some(mut leg) = self.dialogs.get_mut(&source_key) else {
                return Vec::new();
            };
            if let Some(tag) = to_tag.clone() {
                leg.dialog.remote_tag = Some(tag);
            }
            let has_sdp = msg
                .header("Content-Type")
                .map(|ct| ct.to_ascii_lowercase().starts_with("application/sdp"))
                .unwrap_or(false);
            if has_sdp {
                leg.dialog.remote_sdp = Some(String::from_utf8_lossy(&msg.body).to_string());
            }
            match leg.dialog.uac_transition(uac_event) {
                Ok(state) => state,
                Err(e) => {
                    trace!(call_id = %call_id, error = %e, "UAC dialog transition failed");
                    return Vec::new();
                }
            }
        };
        self.emit_dialog(&source_key);

        let uas_event = if status_code < 200 {
            UasEvent::SendProvisional(status_code)
        } else if status_code < 300 {
            UasEvent::SendSuccess
        } else {
            UasEvent::SendErrorResponse(status_code)
        };
        let other_callee_keys: Vec<String> = self
            .find_callee_keys(call_id)
            .into_iter()
            .filter(|key| key != &source_key)
            .collect();
        let forward_response =
            status_code < 300 || status_code >= 600 || other_callee_keys.is_empty();
        if status_code >= 300 && forward_response {
            self.trunk_routes.remove(call_id);
            self.trunk_limits.release_call(call_id);
        }
        if !forward_response {
            self.remove_dialog(&source_key);
            return Vec::new();
        }

        let mut cancellations = Vec::new();
        let should_cancel = (200..300).contains(&status_code) || status_code >= 600;
        if should_cancel {
            for other_key in &other_callee_keys {
                if let Some(other_leg) = self.dialogs.get(other_key).map(|leg| leg.clone()) {
                    if let Some(invite) = other_leg.invite_request.as_ref() {
                        if let Some(cancel_bytes) = build_cancel_from_invite(invite) {
                            cancellations.push(Outbound {
                                bytes: cancel_bytes,
                                addr: other_leg.remote_addr,
                            });
                        }
                    }
                }
                self.remove_dialog(other_key);
            }
        }
        if (200..300).contains(&status_code) {
            self.trunk_routes.remove(call_id);
            if let Some(mut caller_leg) = self.dialogs.get_mut(&peer_key) {
                caller_leg.peer_key = source_key.clone();
            }
        }
        let _ = self.transition_uas(&peer_key, uas_event);
        self.registry.set_call_state(call_id.to_string(), new_state);

        let fwd = self.forward_response_to_peer(msg, &peer_leg);
        debug!(call_id = %call_id, status = status_code, new_state = ?new_state, "response forwarded to peer leg");
        let mut out = vec![fwd];
        out.extend(cancellations);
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

        let Some(source_key) =
            self.resolve_leg_key(call_id, from_tag.as_deref(), to_tag.as_deref())
        else {
            if *method == Method::Ack {
                trace!(call_id = %call_id, "ACK for unknown dialog; ignoring");
                return Vec::new();
            }
            return self.reject(msg, peer, 481, "Call/Transaction Does Not Exist");
        };
        let Some(mut source_leg) = self.dialogs.get(&source_key).map(|leg| leg.clone()) else {
            return self.reject(msg, peer, 481, "Call/Transaction Does Not Exist");
        };
        if source_leg.remote_addr != peer {
            trace!(
                call_id = %call_id,
                expected = %source_leg.remote_addr,
                got = %peer,
                "in-dialog request from unexpected source"
            );
            if *method == Method::Ack {
                return Vec::new();
            }
            return self.reject(msg, peer, 403, "Forbidden");
        }
        if let Some(num) = cseq_num {
            if let Err(e) = source_leg
                .dialog
                .validate_cseq(cseq_method.unwrap_or(""), num)
            {
                trace!(call_id = %call_id, error = %e, "CSeq validation failed");
                return self.reject(msg, peer, 500, "Server Internal Error");
            }
        }
        let peer_key = source_leg.peer_key.clone();
        let peer_leg = self.dialogs.get(&peer_key).map(|leg| leg.clone());
        let mut out = Vec::new();

        let is_reinvite =
            *method == Method::Invite && source_leg.dialog.state == CallState::Established;

        match method {
            Method::Invite if is_reinvite => {
                if let Some(peer_leg) = &peer_leg {
                    out.extend(self.handle_reinvite(&mut source_leg, msg, peer, peer_leg));
                }
            }
            Method::Ack => {
                if let Some(peer_leg) = &peer_leg {
                    out.push(self.forward_request_to_peer(msg, peer_leg));
                }
            }
            Method::Bye => {
                let ok = dialog_response(msg, 200, "OK", &source_leg.dialog.local_tag);
                out.push(Outbound {
                    bytes: ok.into_bytes(),
                    addr: peer,
                });
                let abandoned = source_leg.dialog.state != CallState::Established
                    && peer_leg
                        .as_ref()
                        .map_or(true, |leg| leg.dialog.state != CallState::Established);
                if let Some(info) = &source_leg.queue {
                    self.release_queue_call(info, abandoned);
                }
                if let Some(peer_leg) = &peer_leg {
                    if let Some(info) = &peer_leg.queue {
                        self.release_queue_call(info, abandoned);
                    }
                }
                let _ = self.transition_uas(&source_key, UasEvent::ByeReceived);
                let _ = self.transition_uac(&peer_key, UacEvent::ByeReceived);
                if let Some(peer_leg) = &peer_leg {
                    out.push(self.forward_request_to_peer(msg, peer_leg));
                }
                self.registry
                    .set_call_state(call_id.to_string(), CallState::Terminated);
                if let Some((_, removed)) = self.remove_dialog(&source_key) {
                    Self::stop_leg_playback(&removed);
                    self.stop_leg_ai(&removed);
                }
                if !peer_key.is_empty() {
                    if let Some((_, removed)) = self.remove_dialog(&peer_key) {
                        Self::stop_leg_playback(&removed);
                        self.stop_leg_ai(&removed);
                    }
                }
                self.finish_voicemail_call(call_id);
                self.trunk_routes.remove(call_id);
                self.trunk_limits.release_call(call_id);
                debug!(call_id = %call_id, new_state = ?CallState::Terminated, "dialog terminated by BYE");
            }
            Method::Cancel => {
                if matches!(
                    source_leg.dialog.state,
                    CallState::Trying | CallState::Proceeding | CallState::Ringing
                ) {
                    let ok = dialog_response(msg, 200, "OK", &source_leg.dialog.local_tag);
                    out.push(Outbound {
                        bytes: ok.into_bytes(),
                        addr: peer,
                    });
                    let mut terminated = dialog_response(
                        msg,
                        487,
                        "Request Terminated",
                        &source_leg.dialog.local_tag,
                    );
                    if let Some(cseq_val) = msg.header("CSeq") {
                        let num = cseq_val.split_whitespace().next().unwrap_or("1");
                        terminated.set_header("CSeq", &format!("{num} INVITE"));
                    }
                    out.push(Outbound {
                        bytes: terminated.into_bytes(),
                        addr: peer,
                    });
                    for callee_key in self.find_callee_keys(call_id) {
                        if let Some(callee_leg) =
                            self.dialogs.get(&callee_key).map(|leg| leg.clone())
                        {
                            if let Some(info) = &callee_leg.queue {
                                self.release_queue_call(info, true);
                            }
                            if let Some(invite) = callee_leg.invite_request.as_ref() {
                                if let Some(cancel_bytes) = build_cancel_from_invite(invite) {
                                    out.push(Outbound {
                                        bytes: cancel_bytes,
                                        addr: callee_leg.remote_addr,
                                    });
                                }
                            }
                        }
                        self.remove_dialog(&callee_key);
                    }
                    if let Some(info) = &source_leg.queue {
                        self.release_queue_call(info, true);
                    }
                    let _ = self.transition_uas(&source_key, UasEvent::SendErrorResponse(487));
                    self.registry
                        .set_call_state(call_id.to_string(), CallState::Terminated);
                    if let Some((_, removed)) = self.remove_dialog(&source_key) {
                        Self::stop_leg_playback(&removed);
                        self.stop_leg_ai(&removed);
                    }
                    if !peer_key.is_empty() {
                        if let Some((_, removed)) = self.remove_dialog(&peer_key) {
                            Self::stop_leg_playback(&removed);
                            self.stop_leg_ai(&removed);
                        }
                    }
                    self.finish_voicemail_call(call_id);
                    self.trunk_routes.remove(call_id);
                    self.trunk_limits.release_call(call_id);
                }
            }
            Method::Refer => {
                out.extend(self.handle_refer(&source_leg, msg, peer, call_id));
            }
            Method::Info => {
                if let Some(peer_leg) = &peer_leg {
                    out.extend(self.handle_info(&source_leg, msg, peer, call_id, peer_leg));
                } else if let Some(ivr) = &source_leg.local_ivr {
                    out.extend(self.handle_ivr_info(&source_leg, ivr, msg, peer));
                } else if self.voicemail_sessions.contains_key(call_id) {
                    out.extend(self.handle_voicemail_info(&source_leg, call_id, msg, peer));
                }
            }
            Method::Update => {
                if let Some(peer_leg) = &peer_leg {
                    out.extend(self.handle_update(&mut source_leg, msg, peer, call_id, peer_leg));
                }
            }
            Method::Prack => {
                if let Some(peer_leg) = &peer_leg {
                    out.extend(self.handle_prack(&mut source_leg, msg, peer, call_id, peer_leg));
                }
            }
            _ => {
                if let Some(peer_leg) = &peer_leg {
                    out.push(self.forward_request_to_peer(msg, peer_leg));
                }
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
        peer_leg: &CallLeg,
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
            let mut ok = dialog_response(msg, 200, "OK", &leg.dialog.local_tag);
            ok.set_header("Content-Type", "application/sdp");
            ok.body = answer_sdp.into_bytes();
            ok.set_header("Content-Length", &ok.body.len().to_string());
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward re-INVITE to other leg
            out.push(self.forward_request_to_peer(msg, peer_leg));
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
        leg: &CallLeg,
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
        let our_tag = new_local_tag();
        let uac_dialog = pbx_core::model::Dialog::new_uac(new_call_id.clone(), our_tag.clone(), 1);

        let new_leg_key = dialog_key(&new_call_id, &our_tag);
        let from_user = leg.dialog.remote_tag.as_deref().unwrap_or("unknown");
        self.insert_dialog(
            new_leg_key.clone(),
            CallLeg {
                dialog: uac_dialog,
                remote_addr: target_ep.source,
                relay: None,
                peer_key: String::new(),
                invite_request: None,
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

    fn play_ivr_prompt(leg: &CallLeg, relay: &RtpRelay, prompt: &Playlist, payload: PayloadCodec) {
        if let Ok(mut handles) = leg.playback_handles.lock() {
            for handle in handles.drain(..) {
                handle.stop();
            }
            if let Some(handle) = relay.play_at(0, true, prompt.play(), payload) {
                handles.push(handle);
            }
        }
    }

    fn handle_ivr_info(
        &self,
        leg: &CallLeg,
        ivr: &LocalIvr,
        msg: &SipMessage,
        peer: SocketAddr,
    ) -> Vec<Outbound> {
        if leg.dialog.state != CallState::Established {
            return self.reject(msg, peer, 481, "Call/Transaction Does Not Exist");
        }
        let Some(info) =
            crate::dtmf::parse_info_dtmf(msg.header("Content-Type").unwrap_or(""), &msg.body)
        else {
            return self.reject(msg, peer, 415, "Unsupported Media Type");
        };
        if let Some(prompt) = ivr.menu.prompt(info.digit) {
            let (Some(relay), Some(payload)) = (&leg.relay, ivr.payload) else {
                return self.reject(msg, peer, 488, "Not Acceptable Here");
            };
            Self::play_ivr_prompt(leg, relay, prompt, payload);
        }
        vec![Outbound {
            bytes: dialog_response(msg, 200, "OK", &leg.dialog.local_tag).into_bytes(),
            addr: peer,
        }]
    }

    /// Handle SIP INFO carrying DTMF (`application/dtmf-relay` / `application/dtmf`).
    ///
    /// When the opposite leg negotiated RFC 4733 telephone-events the digit is
    /// injected as RTP and the INFO is consumed; otherwise INFO is forwarded.
    fn handle_info(
        &self,
        leg: &CallLeg,
        msg: &SipMessage,
        peer: SocketAddr,
        call_id: &str,
        peer_leg: &CallLeg,
    ) -> Vec<Outbound> {
        let content_type = msg.header("Content-Type").unwrap_or("");
        let Some(info) = crate::dtmf::parse_info_dtmf(content_type, &msg.body) else {
            debug!(call_id = %call_id, content_type = %content_type, "INFO without parsable DTMF");
            let err = response_to(msg, 415, "Unsupported Media Type");
            return vec![Outbound {
                bytes: err.into_bytes(),
                addr: peer,
            }];
        };

        let from_caller = leg.dialog.role == DialogRole::Uas;
        let relay = leg.relay.clone().or_else(|| peer_leg.relay.clone());
        let duration_ms = info.duration_ms.unwrap_or(160);
        let bridged = relay
            .map(|relay| relay.send_dtmf_at(0, !from_caller, info.digit, duration_ms))
            .unwrap_or(false);

        self.registry.send_event(Event::DtmfReceived {
            call_id: call_id.to_string(),
            digit: info.digit.as_char(),
            duration_ms: info
                .duration_ms
                .map(|value| value.min(u16::MAX as u32) as u16),
            volume: None,
        });
        debug!(
            call_id = %call_id,
            digit = %info.digit,
            duration = ?info.duration_ms,
            bridged,
            "DTMF received"
        );

        let ok = dialog_response(msg, 200, "OK", &leg.dialog.local_tag);
        let mut out = vec![Outbound {
            bytes: ok.into_bytes(),
            addr: peer,
        }];
        if !bridged {
            out.push(self.forward_request_to_peer(msg, peer_leg));
        }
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
        peer_leg: &CallLeg,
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
            let mut ok = dialog_response(msg, 200, "OK", &leg.dialog.local_tag);
            ok.set_header("Content-Type", "application/sdp");
            ok.body = answer_sdp.into_bytes();
            ok.set_header("Content-Length", &ok.body.len().to_string());
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward UPDATE to other leg with SDP
            out.push(self.forward_request_to_peer(msg, peer_leg));
        } else {
            // UPDATE without SDP - just acknowledge session refresh
            let ok = response_to(msg, 200, "OK");
            out.push(Outbound {
                bytes: ok.into_bytes(),
                addr: peer,
            });

            // Forward UPDATE to other leg
            out.push(self.forward_request_to_peer(msg, peer_leg));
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
        peer_leg: &CallLeg,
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
        let ok = dialog_response(msg, 200, "OK", &leg.dialog.local_tag);
        out.push(Outbound {
            bytes: ok.into_bytes(),
            addr: peer,
        });

        // Forward PRACK to other leg
        out.push(self.forward_request_to_peer(msg, peer_leg));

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

fn strip_authorization(msg: &mut SipMessage) {
    msg.headers
        .retain(|header| !header.name.eq_ignore_ascii_case("Authorization"));
}

fn rewrite_request_user(msg: &mut SipMessage, user: &str) {
    if let StartLine::Request { request_uri, .. } = &mut msg.start {
        if let Some(idx) = request_uri.find('@') {
            let tail = request_uri[idx..].to_string();
            *request_uri = format!("sip:{user}{tail}");
        }
    }
}

fn empty_playback_handles() -> Arc<Mutex<Vec<PlaybackHandle>>> {
    Arc::new(Mutex::new(Vec::new()))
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

    #[test]
    fn maps_webhook_actions_to_routes() {
        let cause = webhook_response_route(RouteWebhookResponse::Hangup {
            code: None,
            reason: None,
            cause: Some(17),
        });
        assert!(matches!(
            cause,
            Some(DialplanRoute::Reject { code: 486, .. })
        ));
        let empty_dial = webhook_response_route(RouteWebhookResponse::Dial {
            destination: "  ".to_string(),
            record: None,
        });
        assert!(empty_dial.is_none());
        let playback = webhook_response_route(RouteWebhookResponse::Playback {
            files: vec!["welcome".to_string()],
            record: None,
        });
        assert!(matches!(playback, Some(DialplanRoute::Local { .. })));
        assert!(webhook_response_route(RouteWebhookResponse::Dialplan).is_none());
        assert!(webhook_response_route(RouteWebhookResponse::Continue).is_none());
    }
}
