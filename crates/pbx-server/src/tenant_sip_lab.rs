use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context};
use pbx_acd::wholesale_routing::RoutingProfile;
use pbx_api::{Tenancy, TenantCdr};
use pbx_core::model::CallState;
use pbx_core::{Auth, AuthScheme, Event};
use pbx_license::LicenseManager;
use pbx_media::sdp::SdpSession;
use pbx_media::srtp::SrtpCryptoSuite;
use pbx_sip::message::response_to;
use pbx_sip::tenant::{CarrierBreakerConfig, PrepaidDispatch, TenantLimits, TenantSip};
use pbx_sip::{
    cseq_method, parameter, parse_message, uri_user, DrainController, InboundMessage, Method,
    Outbound, SharedCallAdmission, SipMessage, TransactionLayer, TransportHub, UdpTransport,
};
use pbx_voicemail::VoicemailStore;
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

mod billing;
use billing::{Billing, PostpaidConfig, PrepaidConfig};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantConfig {
    pub id: String,
    pub bind: SocketAddr,
    pub account: Vec<AccountConfig>,
    tls: Option<TlsPilot>,
    routing: Option<RoutingConfig>,
    limits: Option<TenantLimits>,
    voicemail_dir: Option<PathBuf>,
    #[serde(default)]
    voicemail_extensions: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub extension: String,
    pub password_env: String,
    media: Option<MediaPeer>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct MediaPeer {
    sip_peer: SocketAddr,
    rtp_peer: SocketAddr,
}

type MediaPeers = HashMap<String, MediaPeer>;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoutingConfig {
    profile: String,
    targets: HashMap<String, SocketAddr>,
    breaker: Option<CarrierBreakerConfig>,
    #[serde(default)]
    carrier_limits: HashMap<String, TenantLimits>,
    prepaid: Option<PrepaidConfig>,
    postpaid: Option<PostpaidConfig>,
}

struct UdpRouting {
    profile: RoutingProfile,
    targets: HashMap<String, SocketAddr>,
    billing: Option<Billing>,
}

impl UdpRouting {
    async fn handle(
        &mut self,
        handler: &TenantSip,
        bytes: &[u8],
        peer: SocketAddr,
    ) -> Vec<Outbound> {
        let Ok(message) = parse_message(bytes) else {
            return Vec::new();
        };
        let number = (message.method() == Some(&Method::Invite))
            .then(|| message.request_uri().and_then(uri_user))
            .flatten();
        let routes = number
            .and_then(|number| self.profile.rank(&number, SystemTime::now().into()).ok())
            .unwrap_or_default();
        let Some(billing) = &mut self.billing else {
            return handler.handle_ranked_udp(bytes, peer, &routes, &self.targets);
        };
        let mut outbound = match handler.prepare_prepaid_udp(bytes, peer, &routes, &self.targets) {
            PrepaidDispatch::Immediate(outbound) => outbound,
            PrepaidDispatch::Reserve(invite) => billing.admit(invite, handler).await,
        };
        if let Some(id) = message.header("Call-ID") {
            outbound.extend(billing.observe(handler, id, false).await);
        }
        outbound
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TlsPilot {
    cert: PathBuf,
    key: PathBuf,
    peers: HashSet<IpAddr>,
}

impl TlsPilot {
    fn validate(&self, cfg: &TenantConfig) -> anyhow::Result<()> {
        fn private(ip: IpAddr) -> bool {
            ip.is_loopback()
                || match ip {
                    IpAddr::V4(ip) => ip.is_private(),
                    IpAddr::V6(ip) => ip.is_unique_local(),
                }
        }
        if !private(cfg.bind.ip())
            || self.peers.is_empty()
            || self.peers.iter().any(|ip| !private(*ip))
        {
            bail!("tenant SIP TLS pilot requires a private bind IP and explicit private peer IPs");
        }
        if cfg.voicemail_dir.is_some() || !cfg.voicemail_extensions.is_empty() {
            bail!("tenant SIP TLS pilot does not support voicemail");
        }
        let media_accounts = cfg
            .account
            .iter()
            .filter(|account| account.media.is_some())
            .count();
        if media_accounts != 0 && media_accounts != cfg.account.len() {
            bail!("tenant SIP TLS pilot requires media peers on every account or none");
        }
        Ok(())
    }
}

enum TenantTransport {
    LoopbackUdp(UdpTransport),
    PrivateTls(Arc<TransportHub>, mpsc::Receiver<InboundMessage>),
}

#[derive(Default)]
pub struct TenantListeners {
    listeners: Vec<TenantTasks>,
    _writer_lock: Option<std::fs::File>,
}

struct TenantTasks {
    handler: Arc<TenantSip>,
    sip: tokio::task::JoinHandle<()>,
    cdr: tokio::task::JoinHandle<()>,
}

impl TenantListeners {
    pub async fn start(
        configs: &[TenantConfig],
        global_udp: SocketAddr,
        tenancy: Option<&Arc<Tenancy>>,
        global_voicemail: Option<&Arc<VoicemailStore>>,
        drain: DrainController,
        license: Arc<LicenseManager>,
        admission: Arc<SharedCallAdmission>,
    ) -> anyhow::Result<Self> {
        if configs.is_empty() {
            return Ok(Self::default());
        }
        let tenancy = tenancy.context("SIP lab tenants require [tenancy]")?;
        let writer_lock = tenancy
            .lock_sip_writer()
            .context("tenant SIP requires exclusive access to the state database")?;

        let mut ids = HashSet::new();
        let mut binds = HashSet::new();
        let mut passwords = HashSet::new();
        let mut peer_addrs = HashSet::new();
        let mut voicemail_dirs = HashSet::new();
        if let Some(store) = global_voicemail {
            voicemail_dirs.insert(store.root().canonicalize()?);
        }
        let mut prepared = Vec::with_capacity(configs.len());
        for cfg in configs {
            if !ids.insert(&cfg.id) || !tenancy.contains_tenant(&cfg.id).await? {
                bail!(
                    "SIP lab tenant '{}' must exist in the console and appear only once",
                    cfg.id
                );
            }
            if cfg.bind.port() == 0 || !binds.insert(cfg.bind) {
                bail!(
                    "tenant '{}' requires a unique SIP listener address with a nonzero port",
                    cfg.id
                );
            }
            if let Some(pilot) = &cfg.tls {
                pilot.validate(cfg)?;
            } else if !cfg.bind.ip().is_loopback() {
                bail!("tenant '{}' UDP listener must remain on loopback", cfg.id);
            }
            if cfg.account.is_empty() {
                bail!("SIP lab tenant '{}' requires at least one account", cfg.id);
            }
            let mut accounts = Vec::with_capacity(cfg.account.len());
            let mut media = MediaPeers::new();
            for account in &cfg.account {
                let password = std::env::var(&account.password_env)
                    .ok()
                    .filter(|value| value.len() >= 16 && !value.chars().any(char::is_whitespace))
                    .with_context(|| format!("SIP lab tenant '{}' requires a password of at least 16 non-whitespace characters in {}", cfg.id, account.password_env))?;
                if !passwords.insert(password.clone()) {
                    bail!("SIP lab accounts must not reuse passwords");
                }
                let extension = &account.extension;
                if let Some(peer) = account.media {
                    for addr in [peer.sip_peer, peer.rtp_peer] {
                        let allowed = cfg.tls.as_ref().map_or_else(
                            || addr.ip().is_loopback(),
                            |tls| {
                                tls.peers.contains(&addr.ip())
                                    && addr.is_ipv4() == cfg.bind.is_ipv4()
                            },
                        );
                        if !allowed || addr.port() == 0 || !peer_addrs.insert(addr) {
                            bail!("tenant media requires unique, allowed SIP and RTP endpoints with nonzero ports");
                        }
                    }
                    if peer.sip_peer.ip() != peer.rtp_peer.ip() {
                        bail!("SIP and RTP peer IPs must match for a SIP lab account");
                    }
                    media.insert(extension.clone(), peer);
                }
                let auth = Auth::new(extension, extension, password)
                    .with_scheme(AuthScheme::Sha256)
                    .with_realm(format!("sip-lab-{}", cfg.id));
                accounts.push((extension.clone(), auth));
            }
            let mut handler = TenantSip::new(cfg.bind, cfg.bind.ip(), cfg.bind.ip(), accounts)?
                .with_call_policy(drain.clone(), license.clone())
                .with_shared_call_admission(admission.clone());
            if let Some(limits) = cfg.limits {
                if cfg.tls.is_some() {
                    bail!("tenant INVITE limits require a UDP loopback listener");
                }
                handler = handler
                    .with_tenant_limits(limits)
                    .with_context(|| format!("invalid INVITE limits for tenant '{}'", cfg.id))?;
            }
            match (&cfg.voicemail_dir, cfg.voicemail_extensions.as_slice()) {
                (None, []) => {}
                (Some(dir), extensions) if !extensions.is_empty() => {
                    let mailboxes: HashSet<_> = extensions.iter().cloned().collect();
                    if mailboxes.len() != extensions.len()
                        || mailboxes.iter().any(|ext| {
                            pbx_voicemail::store::validate_mailbox_id(ext).is_err()
                                || !ext.bytes().all(|byte| byte.is_ascii_digit())
                                || cfg.account.iter().any(|account| account.extension == *ext)
                        })
                    {
                        bail!("SIP lab voicemail requires unique numeric extensions outside the account list");
                    }
                    std::fs::create_dir_all(dir)?;
                    let dir = dir.canonicalize()?;
                    if voicemail_dirs
                        .iter()
                        .any(|known| dir.starts_with(known) || known.starts_with(&dir))
                    {
                        bail!("SIP lab voicemail directories must not overlap each other or global voicemail");
                    }
                    voicemail_dirs.insert(dir.clone());
                    let store = Arc::new(VoicemailStore::open(dir)?);
                    for mailbox in &mailboxes {
                        store.ensure_mailbox(mailbox, None)?;
                    }
                    tenancy.bind_voicemail(&cfg.id, store.clone()).await?;
                    handler = handler.with_voicemail(store, mailboxes);
                }
                _ => {
                    bail!("SIP lab voicemail requires both voicemail_dir and voicemail_extensions")
                }
            }
            if let Some(breaker) = cfg.routing.as_ref().and_then(|routing| routing.breaker) {
                handler = handler
                    .with_carrier_breaker(breaker)
                    .with_context(|| format!("invalid carrier breaker for tenant '{}'", cfg.id))?;
            }
            if let Some(routing) = &cfg.routing {
                if routing
                    .carrier_limits
                    .keys()
                    .any(|carrier| !routing.targets.contains_key(carrier))
                {
                    bail!(
                        "tenant '{}' carrier limits require a matching carrier target",
                        cfg.id
                    );
                }
                handler = handler
                    .with_carrier_limits(routing.carrier_limits.clone())
                    .with_context(|| format!("invalid carrier limits for tenant '{}'", cfg.id))?;
            }
            let handler = Arc::new(handler);
            let transport = if let Some(tls) = &cfg.tls {
                let (hub, inbound) = TransportHub::bind_tls_for_peers(
                    cfg.bind,
                    tls.cert.clone(),
                    tls.key.clone(),
                    tls.peers.clone(),
                )
                .await
                .with_context(|| format!("cannot bind tenant '{}' TLS listener", cfg.id))?;
                TenantTransport::PrivateTls(hub, inbound)
            } else {
                let socket = UdpTransport::bind(cfg.bind).await.with_context(|| {
                    format!("cannot bind SIP lab tenant '{}' on {}", cfg.id, cfg.bind)
                })?;
                TenantTransport::LoopbackUdp(socket)
            };
            if matches!(&transport, TenantTransport::LoopbackUdp(_)) {
                for binding in tenancy.udp_registrations(&cfg.id, cfg.bind).await? {
                    if cfg
                        .account
                        .iter()
                        .any(|account| account.extension == binding.aor)
                        && media
                            .get(&binding.aor)
                            .is_none_or(|peer| peer.sip_peer == binding.source)
                    {
                        handler.restore_udp_registration(binding);
                    }
                }
            }
            let routing = if let Some(config) = &cfg.routing {
                if cfg.tls.is_some() {
                    bail!("ranked tenant trunks are only available on UDP loopback listeners");
                }
                let profile = tenancy
                    .load_outbound_profile(&cfg.id, &config.profile)
                    .await?
                    .with_context(|| {
                        format!(
                            "outbound routing profile '{}' not found for tenant '{}'",
                            config.profile, cfg.id
                        )
                    })?;
                if profile.carrier_ids().count() != config.targets.len()
                    || profile
                        .carrier_ids()
                        .any(|id| !config.targets.contains_key(id))
                {
                    bail!("tenant routing requires exactly one target for each carrier in the profile");
                }
                for target in config.targets.values() {
                    if !target.ip().is_loopback()
                        || target.port() == 0
                        || target.is_ipv4() != cfg.bind.is_ipv4()
                        || (target.port() == global_udp.port()
                            && (global_udp.ip().is_unspecified() || global_udp.ip() == target.ip()))
                        || !peer_addrs.insert(*target)
                    {
                        bail!("tenant trunk targets must be unique loopback endpoints outside the default SIP listener");
                    }
                }
                let billing = match (&config.prepaid, &config.postpaid) {
                    (Some(_), Some(_)) => bail!(
                        "tenant '{}' cannot enable prepaid and postpaid together",
                        cfg.id
                    ),
                    (Some(settings), None) => Some(
                        Billing::load_prepaid(tenancy.clone(), &cfg.id, settings)
                            .await
                            .with_context(|| {
                                format!("cannot initialize lab prepaid for tenant '{}'", cfg.id)
                            })?,
                    ),
                    (None, Some(settings)) => Some(
                        Billing::load_postpaid(tenancy.clone(), &cfg.id, settings)
                            .await
                            .with_context(|| {
                                format!("cannot initialize lab postpaid for tenant '{}'", cfg.id)
                            })?,
                    ),
                    (None, None) => None,
                };
                Some(UdpRouting {
                    profile,
                    targets: config.targets.clone(),
                    billing,
                })
            } else {
                None
            };
            prepared.push((&cfg.id, cfg.bind, handler, transport, media, routing));
        }
        if !binds.is_disjoint(&peer_addrs) {
            bail!("SIP lab peer endpoints cannot overlap a SIP lab listener");
        }

        for (id, _, _, _, _, routing) in &prepared {
            tenancy.recover_calls(id, unix_ms()).await?;
            if let Some(billing) = routing.as_ref().and_then(|route| route.billing.as_ref()) {
                billing
                    .recover()
                    .await
                    .with_context(|| format!("cannot recover lab billing for tenant '{id}'"))?;
            }
        }
        let listeners = prepared
            .into_iter()
            .map(|(id, bind, handler, transport, media, routing)| {
                let protocol = match &transport {
                    TenantTransport::LoopbackUdp(_) => "udp-loopback",
                    TenantTransport::PrivateTls(..) => "tls-signaling",
                };
                info!(tenant = %id, %bind, protocol, "SIP tenant listener started");
                let udp = matches!(&transport, TenantTransport::LoopbackUdp(_)).then_some(bind);
                let cdr = tokio::spawn(record_state(
                    tenancy.clone(),
                    id.clone(),
                    handler.clone(),
                    udp,
                    handler.subscribe_events(),
                ));
                let sip = match transport {
                    TenantTransport::LoopbackUdp(socket) => {
                        tokio::spawn(serve(socket, handler.clone(), media, routing))
                    }
                    TenantTransport::PrivateTls(hub, inbound) => {
                        tokio::spawn(serve_tls(hub, inbound, handler.clone(), media))
                    }
                };
                TenantTasks { handler, sip, cdr }
            })
            .collect();
        Ok(Self {
            listeners,
            _writer_lock: Some(writer_lock),
        })
    }

    pub fn active_calls(&self) -> usize {
        self.listeners
            .iter()
            .map(|tasks| tasks.handler.active_calls())
            .sum()
    }
}

impl Drop for TenantListeners {
    fn drop(&mut self) {
        for tasks in &self.listeners {
            tasks.sip.abort();
            tasks.cdr.abort();
        }
    }
}

fn unix_ms() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
}

async fn record_state(
    tenancy: Arc<Tenancy>,
    id: String,
    handler: Arc<TenantSip>,
    udp: Option<SocketAddr>,
    mut events: broadcast::Receiver<Event>,
) {
    let mut calls = HashMap::<String, TenantCdr>::new();
    loop {
        match events.recv().await {
            Ok(Event::CallCreated(session)) => {
                let call_id = session.call_id.clone();
                calls.insert(
                    session.call_id.clone(),
                    TenantCdr {
                        id: session.id.to_string(),
                        call_id: session.call_id,
                        source: session.from,
                        destination: session.to,
                        started_ms: unix_ms(),
                        answered_ms: None,
                        ended_ms: 0,
                    },
                );
                if let Err(error) = tenancy.save_cdr(&id, &calls[&call_id]).await {
                    warn!(tenant = %id, %error, "failed to journal tenant call start");
                }
            }
            Ok(Event::CallStateChanged {
                call_id,
                state: CallState::Established,
            }) => {
                if let Some(cdr) = calls.get_mut(&call_id) {
                    cdr.answered_ms
                        .get_or_insert_with(|| unix_ms().max(cdr.started_ms));
                    if let Err(error) = tenancy.save_cdr(&id, cdr).await {
                        warn!(tenant = %id, %error, "failed to journal tenant call answer");
                    }
                }
            }
            Ok(Event::CallStateChanged {
                call_id,
                state: CallState::Terminated,
            }) => {
                if let Some(mut cdr) = calls.remove(&call_id) {
                    cdr.ended_ms = unix_ms().max(cdr.answered_ms.unwrap_or(cdr.started_ms));
                    if let Err(error) = tenancy.save_cdr(&id, &cdr).await {
                        warn!(tenant = %id, %error, "failed to save tenant CDR");
                    }
                }
            }
            Ok(
                Event::EndpointRegistered(pbx_core::ContactBinding { aor, .. })
                | Event::EndpointUnregistered { aor }
                | Event::EndpointContactRemoved { aor, .. },
            ) => {
                if let Some(listener) = udp {
                    let bindings = handler.registrations(&aor);
                    if let Err(error) = tenancy
                        .save_udp_registrations(&id, listener, &aor, &bindings)
                        .await
                    {
                        warn!(tenant = %id, %error, "failed to journal tenant registration");
                    }
                }
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                calls.clear();
                warn!(tenant = %id, skipped, "tenant CDR event subscriber lagged");
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

fn authorize_media(
    message: &mut SipMessage,
    peer: SocketAddr,
    media: &MediaPeers,
    secure: bool,
) -> Option<()> {
    let extension_header = if message.is_request() {
        if message.method() != Some(&Method::Invite)
            || message.header("Replaces").is_some()
            || message
                .header("To")
                .and_then(|to| parameter(to, "tag"))
                .is_some()
        {
            return None;
        }
        "From"
    } else {
        if cseq_method(message) != Some(Method::Invite)
            || !message
                .status_code()
                .is_some_and(|status| (200..300).contains(&status))
        {
            return None;
        }
        "To"
    };
    let configured = media.get(&uri_user(message.header(extension_header)?)?)?;
    if configured.sip_peer != peer
        || !message
            .header("Content-Type")?
            .trim()
            .eq_ignore_ascii_case("application/sdp")
    {
        return None;
    }
    let session = SdpSession::parse(&message.body)?;
    let [stream] = session.media.as_slice() else {
        return None;
    };
    let protocol = if secure { "RTP/SAVP" } else { "RTP/AVP" };
    let mut crypto_lines = stream
        .lines
        .iter()
        .chain(&session.session_lines)
        .filter(|line| line.trim().to_ascii_lowercase().starts_with("a=crypto:"));
    let crypto = if secure {
        let attr = stream.crypto.as_ref()?;
        if attr.tag == 0
            || attr.suite != SrtpCryptoSuite::AesCm128HmacSha1_80
            || crypto_lines.next()?.trim() != attr.to_line()
            || crypto_lines.next().is_some()
        {
            return None;
        }
        format!("{}\r\n", attr.to_line())
    } else {
        if stream.crypto.is_some() || crypto_lines.next().is_some() {
            return None;
        }
        String::new()
    };
    if stream.kind != "audio"
        || stream.protocol != protocol
        || stream.formats.as_slice() != ["0"]
        || !stream.rtcp_mux
        || stream.rtcp_port.is_some()
        || session.audio_addr()? != configured.rtp_peer
    {
        return None;
    }
    let ip = configured.rtp_peer.ip();
    let port = configured.rtp_peer.port();
    let family = if ip.is_ipv4() { "IP4" } else { "IP6" };
    // Only the approved fields cross the boundary; ICE, origin and alternate addresses do not.
    message.body = format!("v=0\r\no=- 0 0 IN {family} {ip}\r\ns=-\r\nc=IN {family} {ip}\r\nt=0 0\r\nm=audio {port} {protocol} 0\r\na=rtcp-mux\r\n{crypto}").into_bytes();
    message.set_header("Content-Length", &message.body.len().to_string());
    Some(())
}

async fn serve_tls(
    hub: Arc<TransportHub>,
    mut inbound: mpsc::Receiver<InboundMessage>,
    handler: Arc<TenantSip>,
    media: MediaPeers,
) {
    while let Some(message) = inbound.recv().await {
        if message.transport != pbx_core::Transport::Tls {
            continue;
        }
        let peer = message.peer;
        let out = if media.is_empty() {
            handler.handle_tls_signaling(&message.data, peer)
        } else {
            secure_tls_message(&handler, message.data, peer, &media).await
        };
        for Outbound { bytes, addr } in out {
            let _ = hub.send(&bytes, addr).await;
        }
    }
}

async fn secure_tls_message(
    handler: &TenantSip,
    data: Vec<u8>,
    peer: SocketAddr,
    media: &MediaPeers,
) -> Vec<Outbound> {
    let Ok(mut sip) = parse_message(&data) else {
        return Vec::new();
    };
    if sip.method() == Some(&Method::Register)
        && !sip
            .header("To")
            .and_then(uri_user)
            .and_then(|ext| media.get(&ext))
            .is_some_and(|configured| configured.sip_peer == peer)
    {
        return vec![Outbound {
            bytes: response_to(&sip, 403, "Forbidden").into_bytes(),
            addr: peer,
        }];
    }
    let invite = sip.method() == Some(&Method::Invite);
    let answer = cseq_method(&sip) == Some(Method::Invite)
        && sip
            .status_code()
            .is_some_and(|status| (200..300).contains(&status));
    if invite || answer {
        if authorize_media(&mut sip, peer, media, true).is_none() {
            return if invite {
                vec![Outbound {
                    bytes: response_to(&sip, 488, "Not Acceptable Here").into_bytes(),
                    addr: peer,
                }]
            } else {
                Vec::new()
            };
        }
        return handler
            .handle_validated_media_tls(&sip.into_bytes(), peer)
            .await;
    }
    handler.handle_tls_signaling(&data, peer)
}

async fn serve(
    socket: UdpTransport,
    handler: Arc<TenantSip>,
    media: MediaPeers,
    routing: Option<UdpRouting>,
) {
    serve_udp(
        socket,
        handler,
        media,
        routing,
        TransactionLayer::new_with_pinned_peers(),
    )
    .await;
}

async fn serve_udp(
    socket: UdpTransport,
    handler: Arc<TenantSip>,
    media: MediaPeers,
    mut routing: Option<UdpRouting>,
    mut transactions: TransactionLayer,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let deadline = routing
            .as_ref()
            .and_then(|route| route.billing.as_ref())
            .and_then(Billing::deadline);
        let outbound = tokio::select! {
            biased;
            _ = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let now = Instant::now();
                let expired = routing.as_mut().and_then(|route| route.billing.as_mut())
                    .map_or_else(Vec::new, |billing| billing.expire(&handler, now));
                transactions.send(expired, now)
            }
            _ = tick.tick() => {
                let now = Instant::now();
                let mut expired = transactions.tick(now);
                if routing.is_some() {
                    for timeout in &expired.timed_out {
                        let handled = handler.handle_carrier_timeout(timeout, now);
                        expired.outbound.extend(transactions.send(handled, now));
                    }
                }
                if let Some(billing) = routing.as_mut().and_then(|route| route.billing.as_mut()) {
                    let handled = billing.checkpoint(&handler).await;
                    expired.outbound.extend(transactions.send(handled, Instant::now()));
                }
                expired.outbound
            },
            packet = socket.recv() => {
                let (data, peer) = match packet {
                    Ok(packet) => packet,
                    Err(error) => {
                        warn!(%error, "SIP lab listener stopped");
                        return;
                    }
                };
                if !peer.ip().is_loopback() {
                    continue;
                }
                let Ok(mut message) = parse_message(&data) else { continue };
                let method = if message.is_request() { message.method().cloned() } else { cseq_method(&message) };
                let has_media = !message.body.is_empty();
                if message.is_request() && method == Some(Method::Register)
                    && message.header("To").and_then(uri_user).and_then(|ext| media.get(&ext)).is_some_and(|configured| configured.sip_peer != peer)
                {
                    let response = response_to(&message, 403, "Forbidden");
                    let _ = socket.send(&response.into_bytes(), peer).await;
                    continue;
                }
                if has_media && authorize_media(&mut message, peer, &media, false).is_none() {
                    if message.is_request() && method == Some(Method::Invite) {
                        let response = response_to(&message, 488, "Not Acceptable Here");
                        let _ = socket.send(&response.into_bytes(), peer).await;
                    }
                    continue;
                }
                if !matches!(method, Some(Method::Register | Method::Invite | Method::Options | Method::Ack | Method::Bye | Method::Cancel)) {
                    continue;
                }
                let data = if has_media { message.into_bytes() } else { data };
                let received = transactions.receive(&data, peer, Instant::now());
                let mut outbound = received.outbound;
                if let Some(bytes) = received.deliver {
                    let handled = if has_media {
                        handler.handle_validated_media_udp(&bytes, peer).await
                    } else if let Some(routing) = &mut routing {
                        routing.handle(&handler, &bytes, peer).await
                    } else {
                        handler.handle_udp(&bytes, peer)
                    };
                    outbound.extend(transactions.send(handled, Instant::now()));
                }
                outbound
            }
        };
        for message in outbound {
            let Outbound { bytes, addr } = message;
            if addr.ip().is_loopback() {
                let _ = socket.send(&bytes, addr).await;
            }
        }
        if let Some(billing) = routing.as_mut().and_then(|route| route.billing.as_mut()) {
            billing.settle().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbx_sip::message::new_branch;

    use sha2::{Digest, Sha256};
    use tokio::net::UdpSocket;

    #[tokio::test]
    async fn sip_lab_keeps_identical_transactions_on_their_own_listener() {
        async fn listener(
            realm: &str,
            media: MediaPeers,
            voicemail: Arc<VoicemailStore>,
        ) -> (SocketAddr, tokio::task::JoinHandle<()>) {
            let socket = UdpTransport::bind("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let addr = socket.local_addr().unwrap();
            let handler = TenantSip::new(
                addr,
                addr.ip(),
                addr.ip(),
                ["1001", "1002"].map(|extension| {
                    (
                        extension.to_string(),
                        Auth::new(
                            extension,
                            extension,
                            format!("{realm}-{extension}-test-only"),
                        )
                        .with_realm(realm)
                        .with_scheme(AuthScheme::Sha256),
                    )
                }),
            )
            .unwrap()
            .with_voicemail(voicemail, HashSet::from(["700".to_string()]));
            (
                addr,
                tokio::spawn(serve(socket, Arc::new(handler), media, None)),
            )
        }

        async fn exchange(client: &UdpSocket, addr: SocketAddr, message: SipMessage) -> SipMessage {
            client.send_to(&message.into_bytes(), addr).await.unwrap();
            receive(client, addr).await
        }

        async fn receive(client: &UdpSocket, addr: SocketAddr) -> SipMessage {
            let mut buffer = [0; 2048];
            let (size, source) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(source, addr);
            parse_message(&buffer[..size]).unwrap()
        }

        async fn authenticate(
            client: &UdpSocket,
            addr: SocketAddr,
            request: SipMessage,
            extension: &str,
            password: &str,
        ) -> SipMessage {
            let challenge = exchange(client, addr, request.clone()).await;
            if request.method() == Some(&Method::Invite) {
                let mut ack = SipMessage::new_request(Method::Ack, request.request_uri().unwrap());
                for name in ["Via", "From", "Call-ID"] {
                    ack.set_header(name, request.header(name).unwrap());
                }
                ack.set_header("To", challenge.header("To").unwrap());
                ack.set_header("CSeq", "1 ACK");
                client.send_to(&ack.into_bytes(), addr).await.unwrap();
            }
            exchange(
                client,
                addr,
                digest_retry(
                    client.local_addr().unwrap(),
                    request,
                    challenge,
                    extension,
                    password,
                    "UDP",
                ),
            )
            .await
        }

        fn digest_retry(
            client: SocketAddr,
            mut request: SipMessage,
            challenge: SipMessage,
            extension: &str,
            password: &str,
            transport: &str,
        ) -> SipMessage {
            assert_eq!(challenge.status_code(), Some(401));
            let challenge =
                pbx_sip::digest::parse_challenge(challenge.header("WWW-Authenticate").unwrap())
                    .unwrap();
            let method = request.method().unwrap().as_str();
            let uri = request.request_uri().unwrap();
            let ha1 = format!(
                "{:x}",
                Sha256::digest(format!("{extension}:{}:{password}", challenge.realm))
            );
            let ha2 = format!("{:x}", Sha256::digest(format!("{method}:{uri}")));
            let response = format!(
                "{:x}",
                Sha256::digest(format!(
                    "{ha1}:{}:00000001:lab-test:auth:{ha2}",
                    challenge.nonce
                ))
            );
            let authorization = format!(
                "Digest username=\"{extension}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\", algorithm=SHA-256, qop=auth, nc=00000001, cnonce=\"lab-test\"",
                challenge.realm, challenge.nonce,
            );
            request.set_header("CSeq", &format!("2 {method}"));
            request.set_header(
                "Via",
                &format!("SIP/2.0/{transport} {client};branch={}", new_branch()),
            );
            request.set_header("Authorization", &authorization);
            request
        }

        fn via(client: &UdpSocket) -> String {
            format!(
                "SIP/2.0/UDP {};branch={}",
                client.local_addr().unwrap(),
                new_branch()
            )
        }

        fn registration(template: &SipMessage, client: &UdpSocket) -> SipMessage {
            let mut registration = template.clone();
            registration.set_header("Via", &via(client));
            registration.set_header(
                "Contact",
                &format!("<sip:1001@{}>", client.local_addr().unwrap()),
            );
            registration
        }

        async fn udp() -> UdpSocket {
            UdpSocket::bind("127.0.0.1:0").await.unwrap()
        }

        fn peer(sip: &UdpSocket, rtp: &UdpSocket) -> MediaPeer {
            MediaPeer {
                sip_peer: sip.local_addr().unwrap(),
                rtp_peer: rtp.local_addr().unwrap(),
            }
        }

        fn offer(message: &mut SipMessage, rtp: &UdpSocket) {
            let port = rtp.local_addr().unwrap().port();
            message.set_header("Content-Type", "application/sdp");
            message.body =
                format!("v=0\r\nc=IN IP4 127.0.0.1\r\nm=audio {port} RTP/AVP 0\r\na=rtcp-mux\r\n")
                    .into_bytes();
        }

        async fn expect_rtp(socket: &UdpSocket, packet: &[u8]) {
            let mut buffer = [0; 64];
            let size = tokio::time::timeout(Duration::from_secs(1), socket.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(&buffer[..size], packet);
        }

        let (phone_a, phone_b, caller_a, caller_b) =
            (udp().await, udp().await, udp().await, udp().await);
        let (answer_a, answer_b, offer_a, offer_b) =
            (udp().await, udp().await, udp().await, udp().await);
        let dir = std::env::temp_dir().join(format!("rusterisk-sip-lab-{}", uuid::Uuid::new_v4()));
        let voicemail_a = Arc::new(VoicemailStore::open(dir.join("alpha")).unwrap());
        let voicemail_b = Arc::new(VoicemailStore::open(dir.join("beta")).unwrap());
        voicemail_a.ensure_mailbox("700", None).unwrap();
        voicemail_b.ensure_mailbox("700", None).unwrap();
        let (a, task_a) = listener(
            "lab-a",
            MediaPeers::from([
                ("1001".into(), peer(&phone_a, &answer_a)),
                ("1002".into(), peer(&caller_a, &offer_a)),
            ]),
            voicemail_a.clone(),
        )
        .await;
        let (b, task_b) = listener(
            "lab-b",
            MediaPeers::from([
                ("1001".into(), peer(&phone_b, &answer_b)),
                ("1002".into(), peer(&caller_b, &offer_b)),
            ]),
            voicemail_b.clone(),
        )
        .await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from = client.local_addr().unwrap();
        let mut request = SipMessage::new_request(Method::Register, "sip:localhost");
        request.set_header("Via", &format!("SIP/2.0/UDP {from};branch=z9hG4bK-shared"));
        request.set_header("From", "<sip:1001@localhost>;tag=shared");
        request.set_header("To", "<sip:1001@localhost>");
        request.set_header("Call-ID", "same-call-id");
        request.set_header("CSeq", "1 REGISTER");
        for (addr, realm, phone) in [
            (a, "lab-a", &phone_a),
            (b, "lab-b", &phone_b),
            (a, "lab-a", &phone_a),
        ] {
            let response = exchange(phone, addr, request.clone()).await;
            assert_eq!(response.status_code(), Some(401));
            let challenge =
                pbx_sip::digest::parse_challenge(response.header("WWW-Authenticate").unwrap())
                    .unwrap();
            assert_eq!(challenge.realm, realm);
        }

        let rejected = authenticate(
            &phone_b,
            b,
            registration(&request, &phone_b),
            "1001",
            "lab-a-1001-test-only",
        )
        .await;
        assert_eq!(rejected.status_code(), Some(401));
        for (addr, phone, password) in [
            (a, &phone_a, "lab-a-1001-test-only"),
            (b, &phone_b, "lab-b-1001-test-only"),
        ] {
            let registered =
                authenticate(phone, addr, registration(&request, phone), "1001", password).await;
            assert_eq!(registered.status_code(), Some(200));
        }

        let mut invite = SipMessage::new_request(Method::Invite, "sip:1001@localhost");
        invite.headers = request.headers.clone();
        invite.set_header("Via", &via(&client));
        invite.set_header("From", "<sip:1002@localhost>;tag=shared-invite");
        invite.set_header("CSeq", "1 INVITE");
        for (addr, phone, password) in [
            (a, &phone_a, "lab-a-1002-test-only"),
            (b, &phone_b, "lab-b-1002-test-only"),
        ] {
            let trying = authenticate(&client, addr, invite.clone(), "1002", password).await;
            assert_eq!(trying.status_code(), Some(100));
            let delivered = receive(phone, addr).await;
            assert_eq!(delivered.method(), Some(&Method::Invite));
            assert_eq!(delivered.header("Call-ID"), Some("same-call-id"));
        }

        invite.set_header("Via", &via(&client));
        invite.set_header("Content-Type", "application/sdp");
        invite.body = b"v=0\r\n".to_vec();
        let response = exchange(&client, a, invite.clone()).await;
        assert_eq!(response.status_code(), Some(488));
        assert_eq!(cseq_method(&response), Some(Method::Invite));

        let mut media_invite = invite;
        media_invite.set_header("Call-ID", "same-media-call-id");
        media_invite.set_header("Via", &via(&caller_a));
        offer(&mut media_invite, &offer_b);
        assert_eq!(
            exchange(&caller_a, a, media_invite.clone())
                .await
                .status_code(),
            Some(488)
        );

        let packet = [0x80, 0, 0, 1, 0, 0, 0, 1, 1, 2, 3, 4, 42];
        let mut offer_destinations = Vec::new();
        for (addr, caller, phone, caller_rtp, callee_rtp, password) in [
            (
                a,
                &caller_a,
                &phone_a,
                &offer_a,
                &answer_a,
                "lab-a-1002-test-only",
            ),
            (
                b,
                &caller_b,
                &phone_b,
                &offer_b,
                &answer_b,
                "lab-b-1002-test-only",
            ),
        ] {
            let mut request = media_invite.clone();
            request.set_header("Via", &via(caller));
            offer(&mut request, caller_rtp);
            let trying = authenticate(caller, addr, request, "1002", password).await;
            assert_eq!(trying.status_code(), Some(100));
            let delivered = receive(phone, addr).await;
            let callee_relay = SdpSession::parse(&delivered.body)
                .unwrap()
                .audio_addr()
                .unwrap();
            assert_ne!(callee_relay, caller_rtp.local_addr().unwrap());

            let mut ok = response_to(&delivered, 200, "OK");
            ok.set_header("To", "<sip:1001@localhost>;tag=media-answer");
            offer(&mut ok, callee_rtp);
            ok.set_header("Content-Length", &ok.body.len().to_string());
            phone.send_to(&ok.into_bytes(), addr).await.unwrap();
            let answered = receive(caller, addr).await;
            assert_eq!(answered.status_code(), Some(200));
            let caller_relay = SdpSession::parse(&answered.body)
                .unwrap()
                .audio_addr()
                .unwrap();
            assert_ne!(caller_relay, callee_rtp.local_addr().unwrap());
            offer_destinations.push(caller_relay);

            caller_rtp.send_to(&packet, caller_relay).await.unwrap();
            expect_rtp(callee_rtp, &packet).await;
            callee_rtp.send_to(&packet, callee_relay).await.unwrap();
            expect_rtp(caller_rtp, &packet).await;
        }
        offer_b
            .send_to(&packet, offer_destinations[0])
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), answer_a.recv(&mut [0; 64]))
                .await
                .is_err()
        );
        let mut voicemail_invite = SipMessage::new_request(Method::Invite, "sip:700@localhost");
        voicemail_invite.set_header("Via", &via(&caller_a));
        voicemail_invite.set_header("From", "<sip:1002@localhost>;tag=voicemail-call");
        voicemail_invite.set_header("To", "<sip:700@localhost>");
        voicemail_invite.set_header("Call-ID", "same-voicemail-call");
        voicemail_invite.set_header("CSeq", "1 INVITE");
        offer(&mut voicemail_invite, &offer_a);
        let trying = authenticate(
            &caller_a,
            a,
            voicemail_invite,
            "1002",
            "lab-a-1002-test-only",
        )
        .await;
        assert_eq!(trying.status_code(), Some(100));
        let answered = receive(&caller_a, a).await;
        assert_eq!(answered.status_code(), Some(200));
        let relay = SdpSession::parse(&answered.body)
            .unwrap()
            .audio_addr()
            .unwrap();
        let mut rtp = packet[..12].to_vec();
        rtp.extend_from_slice(&[0xff; 160]);
        for seq in 1_u16..=5 {
            rtp[2..4].copy_from_slice(&seq.to_be_bytes());
            offer_a.send_to(&rtp, relay).await.unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut bye = SipMessage::new_request(Method::Bye, "sip:700@localhost");
        bye.set_header("Via", &via(&caller_a));
        bye.set_header("From", "<sip:1002@localhost>;tag=voicemail-call");
        bye.set_header("To", answered.header("To").unwrap());
        bye.set_header("Call-ID", "same-voicemail-call");
        bye.set_header("CSeq", "3 BYE");
        assert_eq!(exchange(&caller_a, a, bye).await.status_code(), Some(200));
        assert_eq!(voicemail_a.messages("700", false).unwrap().len(), 1);
        assert!(voicemail_b.messages("700", false).unwrap().is_empty());
        task_a.abort();
        task_b.abort();
        let _ = task_a.await;
        let _ = task_b.await;
        let _ = std::fs::remove_dir_all(dir);

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        type Client = tokio_rustls::client::TlsStream<TcpStream>;

        async fn tls_read(client: &mut Client) -> SipMessage {
            tokio::time::timeout(Duration::from_secs(2), async {
                // Read one frame without consuming the following SIP message.
                let mut frame = Vec::new();
                loop {
                    frame.push(client.read_u8().await.unwrap());
                    let mut parsed = pbx_sip::split_sip_messages(&mut frame).unwrap();
                    if let Some(message) = parsed.pop() {
                        return parse_message(&message).unwrap();
                    }
                }
            })
            .await
            .expect("TLS SIP response")
        }

        async fn tls_exchange(client: &mut Client, sip: SipMessage) -> SipMessage {
            client.write_all(&sip.into_bytes()).await.unwrap();
            tls_read(client).await
        }

        async fn tls_connect(connector: &tokio_rustls::TlsConnector, addr: SocketAddr) -> Client {
            let tcp = TcpStream::connect(addr).await.unwrap();
            connector
                .connect(
                    rustls::pki_types::ServerName::try_from("localhost").unwrap(),
                    tcp,
                )
                .await
                .unwrap()
        }

        fn protect_offer(
            sip: &mut SipMessage,
            socket: &UdpSocket,
            key: &pbx_media::srtp::CryptoAttribute,
        ) {
            offer(sip, socket);
            let sdp = String::from_utf8(sip.body.clone())
                .unwrap()
                .replace("RTP/AVP", "RTP/SAVP");
            sip.body = format!("{sdp}{}\r\n", key.to_line()).into_bytes();
            sip.set_header("Content-Length", &sip.body.len().to_string());
        }

        use pbx_media::srtp::{CryptoAttribute, SrtpContext};
        let (answer_a, answer_b, offer_a, offer_b) =
            (udp().await, udp().await, udp().await, udp().await);
        let tls_dir =
            std::env::temp_dir().join(format!("rusterisk-tenant-tls-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&tls_dir).unwrap();
        let cert = tls_dir.join("cert.pem");
        let key = tls_dir.join("key.pem");
        let issued = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        std::fs::write(&cert, issued.cert.pem()).unwrap();
        std::fs::write(&key, issued.signing_key.serialize_pem()).unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(issued.cert.der().clone()).unwrap();
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
        let mut relay_destinations = Vec::new();
        for (caller_rtp, callee_rtp) in [(&offer_a, &answer_a), (&offer_b, &answer_b)] {
            let ip = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
            let (hub, inbound) = TransportHub::bind_tls_for_peers(
                SocketAddr::new(ip, 0),
                cert.clone(),
                key.clone(),
                [ip].into(),
            )
            .await
            .unwrap();
            let addr = hub.tls_addr().unwrap();
            let mut caller = tls_connect(&connector, addr).await;
            let mut phone = tls_connect(&connector, addr).await;
            let caller_peer = caller.get_ref().0.local_addr().unwrap();
            let phone_peer = phone.get_ref().0.local_addr().unwrap();
            let handler = TenantSip::new(
                addr,
                addr.ip(),
                addr.ip(),
                ["1001", "1002"].map(|ext| {
                    (
                        ext.to_string(),
                        Auth::new(ext, ext, "test-only-password").with_scheme(AuthScheme::Sha256),
                    )
                }),
            )
            .unwrap();
            let peers = MediaPeers::from([
                (
                    "1001".into(),
                    MediaPeer {
                        sip_peer: phone_peer,
                        rtp_peer: callee_rtp.local_addr().unwrap(),
                    },
                ),
                (
                    "1002".into(),
                    MediaPeer {
                        sip_peer: caller_peer,
                        rtp_peer: caller_rtp.local_addr().unwrap(),
                    },
                ),
            ]);
            let task = tokio::spawn(serve_tls(hub, inbound, Arc::new(handler), peers));
            let mut register = request.clone();
            register.set_header(
                "Via",
                &format!("SIP/2.0/TLS {phone_peer};branch={}", new_branch()),
            );
            register.set_header("Contact", &format!("<sip:1001@{phone_peer};transport=tls>"));
            let challenge = tls_exchange(&mut phone, register.clone()).await;
            let retry = digest_retry(
                phone_peer,
                register,
                challenge,
                "1001",
                "test-only-password",
                "TLS",
            );
            assert_eq!(
                tls_exchange(&mut phone, retry).await.status_code(),
                Some(200)
            );

            let mut invite = media_invite.clone();
            invite.set_header(
                "Via",
                &format!("SIP/2.0/TLS {caller_peer};branch={}", new_branch()),
            );
            offer(&mut invite, caller_rtp);
            invite.set_header("Content-Length", &invite.body.len().to_string());
            assert_eq!(
                tls_exchange(&mut caller, invite.clone())
                    .await
                    .status_code(),
                Some(488)
            );
            let suite = SrtpCryptoSuite::AesCm128HmacSha1_80;
            let input_caller = CryptoAttribute::random(1, suite).unwrap();
            let input_callee = CryptoAttribute::random(1, suite).unwrap();
            protect_offer(&mut invite, caller_rtp, &input_caller);
            let challenge = tls_exchange(&mut caller, invite.clone()).await;
            let retry = digest_retry(
                caller_peer,
                invite,
                challenge,
                "1002",
                "test-only-password",
                "TLS",
            );
            assert_eq!(
                tls_exchange(&mut caller, retry).await.status_code(),
                Some(100)
            );
            let forwarded = tls_read(&mut phone).await;
            assert_eq!(forwarded.method(), Some(&Method::Invite));
            assert!(forwarded.header("Via").unwrap().starts_with("SIP/2.0/TLS"));
            let offer_sdp = SdpSession::parse(&forwarded.body).unwrap();
            let callee_relay = offer_sdp.audio_addr().unwrap();
            let to_callee = offer_sdp.media[0].crypto.as_ref().unwrap();
            assert_ne!(to_callee.key, input_caller.key);
            let mut ok = response_to(&forwarded, 200, "OK");
            ok.set_header("To", "<sip:1001@localhost>;tag=secure-answer");
            offer(&mut ok, callee_rtp);
            ok.set_header("Content-Length", &ok.body.len().to_string());
            phone.write_all(&ok.clone().into_bytes()).await.unwrap();
            protect_offer(&mut ok, callee_rtp, &input_callee);
            phone.write_all(&ok.into_bytes()).await.unwrap();
            let answered = tls_read(&mut caller).await;
            assert_eq!(answered.status_code(), Some(200));
            let answer_sdp = SdpSession::parse(&answered.body).unwrap();
            let caller_relay = answer_sdp.audio_addr().unwrap();
            let to_caller = answer_sdp.media[0].crypto.as_ref().unwrap();
            assert_ne!(to_caller.key, input_caller.key);
            assert_ne!(to_caller.key, input_callee.key);
            let mut protected = SrtpContext::from_sdes(&input_caller).unwrap();
            let ciphertext = protected.protect_rtp(&packet).unwrap();
            caller_rtp.send_to(&packet, caller_relay).await.unwrap();
            assert!(
                tokio::time::timeout(Duration::from_millis(30), callee_rtp.recv(&mut [0; 64]))
                    .await
                    .is_err()
            );
            caller_rtp.send_to(&ciphertext, caller_relay).await.unwrap();
            let mut buffer = [0; 64];
            let len = tokio::time::timeout(Duration::from_secs(1), callee_rtp.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                SrtpContext::from_sdes(to_callee)
                    .unwrap()
                    .unprotect_rtp(&buffer[..len])
                    .unwrap(),
                packet
            );
            let reverse = SrtpContext::from_sdes(&input_callee)
                .unwrap()
                .protect_rtp(&packet)
                .unwrap();
            callee_rtp.send_to(&reverse, callee_relay).await.unwrap();
            let len = tokio::time::timeout(Duration::from_secs(1), caller_rtp.recv(&mut buffer))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                SrtpContext::from_sdes(to_caller)
                    .unwrap()
                    .unprotect_rtp(&buffer[..len])
                    .unwrap(),
                packet
            );
            relay_destinations.push((task, caller_relay, ciphertext, caller, phone));
        }
        offer_b
            .send_to(&relay_destinations[1].2, relay_destinations[0].1)
            .await
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(50), answer_a.recv(&mut [0; 64]))
                .await
                .is_err()
        );
        for (task, ..) in relay_destinations {
            task.abort();
            let _ = task.await;
        }
        let _ = std::fs::remove_dir_all(tls_dir);

        use pbx_acd::rate_deck::{Rate, RateDeck};
        use pbx_acd::wholesale_routing::{CarrierRoute, HeaderEdit, NumberRewrite};
        let (caller, cheap, alternate, other_tenant) =
            (udp().await, udp().await, udp().await, udp().await);
        let socket = UdpTransport::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let bind = socket.local_addr().unwrap();
        let route = |id: &str, rate, replacement: &str| CarrierRoute {
            id: id.into(),
            priority: 0,
            deck: RateDeck::new([Rate {
                prefix: "1".into(),
                currency: "USD".into(),
                micros_per_minute: rate,
                effective_from: SystemTime::UNIX_EPOCH.into(),
                effective_until: None,
            }])
            .unwrap(),
            rewrite: Some(NumberRewrite::new("1", replacement).unwrap()),
            headers: vec![HeaderEdit::Set {
                name: "X-Rusterisk-Route-Carrier".into(),
                value: id.into(),
            }],
        };
        let routing = UdpRouting {
            profile: RoutingProfile::new(
                "USD",
                vec![
                    route("other", 1, "99"),
                    route("cheap", 2, "55"),
                    route("alternate", 3, "66"),
                ],
            )
            .unwrap(),
            targets: HashMap::from([
                ("cheap".into(), cheap.local_addr().unwrap()),
                ("alternate".into(), alternate.local_addr().unwrap()),
            ]),
            billing: None,
        };
        let handler = TenantSip::new(
            bind,
            bind.ip(),
            bind.ip(),
            [(
                "1002".into(),
                Auth::new("1002", "1002", "test-only-password").with_scheme(AuthScheme::Sha256),
            )],
        )
        .unwrap()
        .with_tenant_limits(TenantLimits {
            max_cps: None,
            max_concurrent: Some(1),
        })
        .unwrap()
        .with_carrier_breaker(CarrierBreakerConfig {
            sample_window: 2,
            min_samples: 1,
            cooldown_secs: 60,
            max_failure_percent: Some(0),
            min_asr_percent: None,
            min_acd_secs: None,
        })
        .unwrap()
        .with_carrier_limits(HashMap::from([(
            "alternate".into(),
            TenantLimits {
                max_cps: None,
                max_concurrent: Some(1),
            },
        )]))
        .unwrap();
        let handler = Arc::new(handler);
        let task = tokio::spawn(serve(
            socket,
            handler.clone(),
            MediaPeers::new(),
            Some(routing),
        ));
        let mut invite = SipMessage::new_request(Method::Invite, "sip:1234@localhost");
        invite.set_header("Via", &via(&caller));
        invite.set_header("From", "<sip:1002@localhost>;tag=ranked");
        invite.set_header("To", "<sip:1234@localhost>");
        invite.set_header("Call-ID", "ranked-failover");
        invite.set_header("CSeq", "1 INVITE");
        invite.set_header("X-Rusterisk-Route-Carrier", "untrusted");
        assert_eq!(
            authenticate(&caller, bind, invite.clone(), "1002", "test-only-password")
                .await
                .status_code(),
            Some(100)
        );
        let first = receive(&cheap, bind).await;
        assert_eq!(
            first.request_uri().and_then(uri_user).as_deref(),
            Some("55234")
        );
        assert_eq!(first.header("X-Rusterisk-Route-Carrier"), Some("cheap"));
        let mut busy = response_to(&first, 503, "Service Unavailable");
        busy.set_header("To", "<sip:1234@localhost>;tag=cheap");
        let busy = busy.into_bytes();
        cheap.send_to(&busy, bind).await.unwrap();
        assert_eq!(receive(&cheap, bind).await.method(), Some(&Method::Ack));
        cheap.send_to(&busy, bind).await.unwrap();
        assert_eq!(receive(&cheap, bind).await.method(), Some(&Method::Ack));
        let second = receive(&alternate, bind).await;
        assert_eq!(
            second.request_uri().and_then(uri_user).as_deref(),
            Some("66234")
        );
        assert_eq!(
            second.header("X-Rusterisk-Route-Carrier"),
            Some("alternate")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), other_tenant.recv(&mut [0; 2048]))
                .await
                .is_err()
        );
        let mut answer = response_to(&second, 200, "OK");
        answer.set_header("To", "<sip:1234@localhost>;tag=alternate");
        alternate.send_to(&answer.into_bytes(), bind).await.unwrap();
        let answered = receive(&caller, bind).await;
        assert_eq!(answered.status_code(), Some(200));
        let failed = handler.carrier_metrics("cheap").unwrap();
        assert_eq!(
            (failed.attempts, failed.completed, failed.carrier_failures),
            (1, 1, 1)
        );
        assert_eq!(failed.asr(), Some(0.0));
        let successful = handler.carrier_metrics("alternate").unwrap();
        assert_eq!((successful.attempts, successful.answered), (1, 1));
        assert_eq!(successful.asr(), Some(1.0));
        assert_eq!(successful.average_call_duration_secs(), None);
        assert!(handler.carrier_metrics("other").is_none());

        let mut limited = invite.clone();
        limited.set_header("Via", &via(&caller));
        limited.set_header("Call-ID", "tenant-concurrency-limit");
        let rejected = authenticate(&caller, bind, limited, "1002", "test-only-password").await;
        assert_eq!(rejected.status_code(), Some(503));
        assert_eq!(rejected.header("Retry-After"), Some("1"));
        assert_eq!(handler.carrier_metrics("alternate").unwrap().attempts, 1);

        for (method, cseq) in [(Method::Ack, "2 ACK"), (Method::Bye, "3 BYE")] {
            let mut request = SipMessage::new_request(method.clone(), "sip:1234@localhost");
            request.set_header("Via", &via(&caller));
            for header in ["From", "To", "Call-ID"] {
                request.set_header(header, answered.header(header).unwrap());
            }
            request.set_header("CSeq", cseq);
            caller.send_to(&request.into_bytes(), bind).await.unwrap();
            assert_eq!(receive(&alternate, bind).await.method(), Some(&method));
        }
        assert_eq!(receive(&caller, bind).await.status_code(), Some(200));
        assert_eq!(
            handler.carrier_metrics("alternate").unwrap().ended_answered,
            1
        );

        invite.set_header("Via", &via(&caller));
        invite.set_header("Call-ID", "skip-open-carrier");
        let trying =
            authenticate(&caller, bind, invite.clone(), "1002", "test-only-password").await;
        assert_eq!(trying.status_code(), Some(100));
        let forwarded = receive(&alternate, bind).await;
        assert_eq!(forwarded.header("Call-ID"), Some("skip-open-carrier"));
        let mut failure = response_to(&forwarded, 503, "Service Unavailable");
        failure.set_header("To", "<sip:1234@localhost>;tag=unavailable");
        alternate
            .send_to(&failure.into_bytes(), bind)
            .await
            .unwrap();
        assert_eq!(receive(&alternate, bind).await.method(), Some(&Method::Ack));
        assert_eq!(receive(&caller, bind).await.status_code(), Some(503));

        invite.set_header("Via", &via(&caller));
        invite.set_header("Call-ID", "all-carriers-open");
        let rejected = authenticate(&caller, bind, invite, "1002", "test-only-password").await;
        assert_eq!(rejected.status_code(), Some(503));
        assert_eq!(handler.carrier_metrics("cheap").unwrap().attempts, 1);
        assert_eq!(handler.carrier_metrics("alternate").unwrap().attempts, 2);
        task.abort();
        let _ = task.await;

        let (caller, cheap, alternate) = (udp().await, udp().await, udp().await);
        let socket = UdpTransport::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let bind = socket.local_addr().unwrap();
        let routing = UdpRouting {
            profile: RoutingProfile::new(
                "USD",
                vec![route("cheap", 2, "55"), route("alternate", 3, "66")],
            )
            .unwrap(),
            targets: HashMap::from([
                ("cheap".into(), cheap.local_addr().unwrap()),
                ("alternate".into(), alternate.local_addr().unwrap()),
            ]),
            billing: None,
        };
        let handler = Arc::new(
            TenantSip::new(
                bind,
                bind.ip(),
                bind.ip(),
                [(
                    "1002".into(),
                    Auth::new("1002", "1002", "test-only-password").with_scheme(AuthScheme::Sha256),
                )],
            )
            .unwrap(),
        );
        let transactions =
            TransactionLayer::with_config_and_pinned_peers(pbx_sip::TransactionConfig {
                t1: Duration::from_millis(20),
                ..Default::default()
            });
        let task = tokio::spawn(serve_udp(
            socket,
            handler.clone(),
            MediaPeers::new(),
            Some(routing),
            transactions,
        ));
        let mut invite = SipMessage::new_request(Method::Invite, "sip:1234@localhost");
        invite.set_header("From", "<sip:1002@localhost>;tag=timer");
        invite.set_header("To", "<sip:1234@localhost>");
        invite.set_header("CSeq", "1 INVITE");
        for call_id in ["timer-failover", "timer-exhausted"] {
            invite.set_header("Via", &via(&caller));
            invite.set_header("Call-ID", call_id);
            let trying =
                authenticate(&caller, bind, invite.clone(), "1002", "test-only-password").await;
            assert_eq!(trying.status_code(), Some(100));
            let first = receive(&cheap, bind).await;
            let mut ringing = response_to(&first, 180, "Ringing");
            ringing.set_header("To", "<sip:1234@localhost>;tag=first");
            cheap.send_to(&ringing.into_bytes(), bind).await.unwrap();
            assert_eq!(receive(&caller, bind).await.status_code(), Some(180));
            let second = receive(&alternate, bind).await;
            assert_eq!(second.header("Call-ID"), Some(call_id));
            assert_eq!(
                second.request_uri().and_then(uri_user).as_deref(),
                Some("66234")
            );
            if call_id == "timer-failover" {
                let mut ringing = response_to(&second, 180, "Ringing");
                ringing.set_header("To", "<sip:1234@localhost>;tag=second");
                alternate
                    .send_to(&ringing.into_bytes(), bind)
                    .await
                    .unwrap();
                assert_eq!(receive(&caller, bind).await.status_code(), Some(180));
                let mut late = response_to(&first, 200, "OK");
                late.set_header("To", "<sip:1234@localhost>;tag=first");
                cheap.send_to(&late.into_bytes(), bind).await.unwrap();
                assert!(tokio::time::timeout(
                    Duration::from_millis(100),
                    caller.recv(&mut [0; 2048])
                )
                .await
                .is_err());
                let mut answer = response_to(&second, 200, "OK");
                answer.set_header("To", "<sip:1234@localhost>;tag=second");
                answer.set_header("X-Rusterisk-Route-Carrier", "alternate");
                alternate.send_to(&answer.into_bytes(), bind).await.unwrap();
                let forwarded = receive(&caller, bind).await;
                assert_eq!(forwarded.status_code(), Some(200));
                assert_eq!(
                    forwarded.header("X-Rusterisk-Route-Carrier"),
                    Some("alternate")
                );
            } else {
                let mut buffer = [0; 2048];
                let (len, peer) =
                    tokio::time::timeout(Duration::from_secs(2), caller.recv_from(&mut buffer))
                        .await
                        .unwrap_or_else(|_| {
                            panic!(
                                "missing 504; active={}, alternate={:?}",
                                handler.active_calls(),
                                handler.carrier_metrics("alternate")
                            )
                        })
                        .unwrap();
                assert_eq!(peer, bind);
                assert_eq!(
                    parse_message(&buffer[..len]).unwrap().status_code(),
                    Some(504)
                );
                assert_eq!(handler.active_calls(), 1);
            }
        }
        assert_eq!(
            handler.carrier_metrics("cheap").unwrap().carrier_failures,
            2
        );
        let alternate_metrics = handler.carrier_metrics("alternate").unwrap();
        assert_eq!(
            (
                alternate_metrics.answered,
                alternate_metrics.carrier_failures
            ),
            (1, 1)
        );
        task.abort();
        let _ = task.await;

        let socket = UdpTransport::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let bind = socket.local_addr().unwrap();
        let (cheap, alternate) = (udp().await, udp().await);
        let routing = UdpRouting {
            profile: RoutingProfile::new(
                "USD",
                vec![route("cheap", 2, "55"), route("alternate", 3, "66")],
            )
            .unwrap(),
            targets: HashMap::from([
                ("cheap".into(), cheap.local_addr().unwrap()),
                ("alternate".into(), alternate.local_addr().unwrap()),
            ]),
            billing: None,
        };
        let quota = TenantLimits {
            max_cps: None,
            max_concurrent: Some(1),
        };
        let handler = Arc::new(
            TenantSip::new(
                bind,
                bind.ip(),
                bind.ip(),
                [(
                    "1002".into(),
                    Auth::new("1002", "1002", "test-only-password").with_scheme(AuthScheme::Sha256),
                )],
            )
            .unwrap()
            .with_carrier_limits(HashMap::from([
                ("cheap".into(), quota),
                ("alternate".into(), quota),
            ]))
            .unwrap(),
        );
        let task = tokio::spawn(serve(
            socket,
            handler.clone(),
            MediaPeers::new(),
            Some(routing),
        ));
        let (first, second, third) = (udp().await, udp().await, udp().await);
        let mut pending_cheap = None;
        for (caller, id, carrier, expected) in [
            (&first, "hold-cheap", &cheap, 100),
            (&second, "skip-full-cheap", &alternate, 100),
            (&third, "all-full", &cheap, 503),
        ] {
            invite.set_header("Via", &via(caller));
            invite.set_header("Call-ID", id);
            let response =
                authenticate(caller, bind, invite.clone(), "1002", "test-only-password").await;
            assert_eq!(response.status_code(), Some(expected));
            if expected == 100 {
                let outbound = receive(carrier, bind).await;
                assert_eq!(outbound.header("Call-ID"), Some(id));
                if id == "hold-cheap" {
                    pending_cheap = Some(outbound);
                }
            }
        }
        let mut unavailable = response_to(&pending_cheap.unwrap(), 503, "Service Unavailable");
        unavailable.set_header("To", "<sip:1234@localhost>;tag=failed");
        cheap
            .send_to(&unavailable.into_bytes(), bind)
            .await
            .unwrap();
        assert_eq!(receive(&cheap, bind).await.method(), Some(&Method::Ack));
        assert_eq!(receive(&first, bind).await.status_code(), Some(503));
        assert_eq!(handler.carrier_metrics("alternate").unwrap().attempts, 1);

        invite.set_header("Via", &via(&third));
        invite.set_header("Call-ID", "reuse-released-slot");
        let response = authenticate(&third, bind, invite, "1002", "test-only-password").await;
        assert_eq!(response.status_code(), Some(100));
        assert_eq!(
            receive(&cheap, bind).await.header("Call-ID"),
            Some("reuse-released-slot")
        );
        task.abort();
        let _ = task.await;
    }
}
