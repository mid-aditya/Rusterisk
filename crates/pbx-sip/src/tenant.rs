use std::collections::{HashMap, HashSet};

use pbx_acd::wholesale_routing::RouteCandidate;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

use pbx_license::LicenseManager;

use pbx_core::accounts::{Aor, Auth, Endpoint, EndpointStore};
use pbx_core::registry::Registry;
use pbx_core::{ContactBinding, CoreError, Event, Transport};
use tokio::sync::broadcast;

pub use crate::handler::{AnsweredCarrierRate, CarrierBreakerConfig, CarrierMetrics, TenantLimits};
use crate::handler::{WholesaleAdmission, WholesaleHop};
use crate::{
    parse_message, DrainController, Outbound, SharedCallAdmission, SipHandler, SipMessage,
};

pub enum PrepaidDispatch<'a> {
    Immediate(Vec<Outbound>),
    Reserve(PendingPrepaidInvite<'a>),
}

/// An authenticated outbound INVITE that has not yet allocated or emitted a carrier leg.
pub struct PendingPrepaidInvite<'a> {
    handler: &'a SipHandler,
    request: SipMessage,
    peer: SocketAddr,
    hops: std::collections::VecDeque<WholesaleHop>,
    number: String,
    call_id: String,
}

impl PendingPrepaidInvite<'_> {
    pub fn number(&self) -> &str {
        &self.number
    }
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    pub fn admit(self, reference: uuid::Uuid) -> Vec<Outbound> {
        self.handler.handle_wholesale_udp(
            &self.request.into_bytes(),
            self.peer,
            self.hops,
            WholesaleAdmission::Reserved(reference),
        )
    }

    pub fn reject(self, status: u16, reason: &str) -> Vec<Outbound> {
        vec![Outbound {
            bytes: crate::message::response_to(&self.request, status, reason).into_bytes(),
            addr: self.peer,
        }]
    }
}

/// In-memory SIP state for an already-selected tenant. The transport must select
/// the tenant before delivering a message and send responses in the same scope.
pub struct TenantSip {
    handler: SipHandler,
    registry: Registry,
}

impl TenantSip {
    pub fn new(
        bind_addr: SocketAddr,
        media_bind_ip: IpAddr,
        advertise_ip: IpAddr,
        accounts: impl IntoIterator<Item = (String, Auth)>,
    ) -> Result<Self, CoreError> {
        let store = EndpointStore::new();
        let mut extensions = HashSet::new();
        let mut auth_ids = HashSet::new();
        let mut auth_users = HashSet::new();
        for (extension, auth) in accounts {
            if extension.is_empty()
                || !extension.bytes().all(|byte| byte.is_ascii_digit())
                || auth.username.trim().is_empty()
                || auth.password.trim().is_empty()
            {
                return Err(CoreError::InvalidConfig(
                    "tenant SIP accounts require a numeric extension and nonempty credentials"
                        .into(),
                ));
            }
            if !extensions.insert(extension.clone())
                || !auth_ids.insert(auth.id.clone())
                || !auth_users.insert(auth.username.clone())
            {
                return Err(CoreError::InvalidConfig(
                    "duplicate tenant SIP extension or authentication identity".into(),
                ));
            }
            let auth_id = auth.id.clone();
            store.add_auth(auth)?;
            store.add_endpoint(
                Endpoint::new(&extension)
                    .with_aor(&extension)
                    .with_auth(auth_id),
            )?;
            store.add_aor(Aor::new(&extension, &extension))?;
        }
        let (registry, _) = Registry::new();
        Ok(Self {
            handler: SipHandler::new(registry.clone(), bind_addr, media_bind_ip, advertise_ip)
                .with_accounts(store)
                .require_account_auth()
                .with_carrier_accounting(),
            registry,
        })
    }

    pub fn with_voicemail(
        mut self,
        store: Arc<pbx_voicemail::VoicemailStore>,
        mailboxes: HashSet<String>,
    ) -> Self {
        self.handler = self
            .handler
            .with_voicemail(store)
            .with_tenant_mailboxes(mailboxes);
        self
    }

    pub fn with_call_policy(
        mut self,
        drain: DrainController,
        license: Arc<LicenseManager>,
    ) -> Self {
        self.handler = self.handler.with_drain(drain).with_license(license);
        self
    }

    pub fn with_shared_call_admission(mut self, admission: Arc<SharedCallAdmission>) -> Self {
        self.handler = self.handler.with_shared_call_admission(admission);
        self
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<Event> {
        self.registry.subscribe()
    }

    pub fn registrations(&self, aor: &str) -> Vec<ContactBinding> {
        self.registry.lookup_all(aor).unwrap_or_default()
    }

    pub fn restore_udp_registration(&self, binding: ContactBinding) {
        if binding.transport == Transport::Udp
            && binding.source.ip().is_loopback()
            && !binding.is_expired()
        {
            self.registry.restore_registration(binding);
        }
    }

    pub fn active_calls(&self) -> usize {
        self.handler.active_calls()
    }

    pub fn handle_udp(&self, datagram: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        self.handler.handle(datagram, peer)
    }

    pub fn with_tenant_limits(mut self, config: TenantLimits) -> Result<Self, CoreError> {
        let config = config
            .validate()
            .map_err(|error| CoreError::InvalidConfig(error.into()))?;
        self.handler = self.handler.with_tenant_limits(config);
        Ok(self)
    }

    pub fn with_carrier_limits(
        mut self,
        limits: HashMap<String, TenantLimits>,
    ) -> Result<Self, CoreError> {
        for (carrier, config) in &limits {
            config.validate().map_err(|error| {
                CoreError::InvalidConfig(format!("carrier '{carrier}': {error}"))
            })?;
        }
        self.handler = self.handler.with_carrier_limits(limits);
        Ok(self)
    }

    pub fn with_carrier_breaker(mut self, config: CarrierBreakerConfig) -> Result<Self, CoreError> {
        let config = config
            .validate()
            .map_err(|err| CoreError::InvalidConfig(err.into()))?;
        self.handler = self.handler.with_carrier_breaker(config);
        Ok(self)
    }

    pub fn carrier_metrics(&self, carrier: &str) -> Option<CarrierMetrics> {
        self.handler.carrier_metrics(carrier)
    }

    /// Route bodyless lab calls using only the egress map provided for this tenant.
    pub fn handle_ranked_udp(
        &self,
        datagram: &[u8],
        peer: SocketAddr,
        candidates: &[RouteCandidate<'_>],
        targets: &HashMap<String, SocketAddr>,
    ) -> Vec<Outbound> {
        let Ok(message) = parse_message(datagram) else {
            return Vec::new();
        };
        if !message.body.is_empty() || !peer.ip().is_loopback() {
            return Vec::new();
        }
        self.handler.handle_wholesale_udp(
            datagram,
            peer,
            Self::wholesale_hops(candidates, targets),
            WholesaleAdmission::Ungated,
        )
    }

    pub fn prepare_prepaid_udp(
        &self,
        datagram: &[u8],
        peer: SocketAddr,
        candidates: &[RouteCandidate<'_>],
        targets: &HashMap<String, SocketAddr>,
    ) -> PrepaidDispatch<'_> {
        let Ok(request) = parse_message(datagram) else {
            return PrepaidDispatch::Immediate(Vec::new());
        };
        if !request.body.is_empty() || !peer.ip().is_loopback() {
            return PrepaidDispatch::Immediate(Vec::new());
        }
        let hops = Self::wholesale_hops(candidates, targets);
        let mut required = false;
        let outbound = self.handler.handle_wholesale_udp(
            datagram,
            peer,
            hops.clone(),
            WholesaleAdmission::Check(&mut required),
        );
        if required {
            if let (Some(call_id), Some(number)) = (
                request.header("Call-ID").map(str::to_owned),
                request.request_uri().and_then(crate::uri_user),
            ) {
                return PrepaidDispatch::Reserve(PendingPrepaidInvite {
                    handler: &self.handler,
                    request,
                    peer,
                    hops,
                    number,
                    call_id,
                });
            }
        }
        PrepaidDispatch::Immediate(outbound)
    }

    pub fn ranked_call_state(&self, call_id: &str) -> Option<pbx_core::model::CallState> {
        self.handler.ranked_call_state(call_id)
    }

    pub fn answered_carrier_rate(&self, call_id: &str) -> Option<AnsweredCarrierRate> {
        self.handler.answered_carrier_rate(call_id)
    }

    pub fn end_ranked_call(&self, call_id: &str) -> Vec<Outbound> {
        self.handler.end_ranked_call(call_id)
    }

    fn wholesale_hops(
        candidates: &[RouteCandidate<'_>],
        targets: &HashMap<String, SocketAddr>,
    ) -> std::collections::VecDeque<WholesaleHop> {
        candidates
            .iter()
            .filter_map(|candidate| {
                let target = *targets.get(candidate.carrier)?;
                if !target.ip().is_loopback() || target.port() == 0 {
                    return None;
                }
                Some(crate::handler::WholesaleHop {
                    carrier: candidate.carrier.to_owned(),
                    target,
                    number: candidate.outgoing_number.clone(),
                    headers: candidate.headers.to_vec(),
                    rate_currency: candidate.rate.currency.clone(),
                    rate_micros_per_minute: candidate.rate.micros_per_minute,
                })
            })
            .collect()
    }

    pub fn handle_carrier_timeout(&self, timeout: &crate::TimedOut, now: Instant) -> Vec<Outbound> {
        self.handler.handle_carrier_timeout(timeout, now)
    }

    /// Signaling from a tenant-scoped TLS listener. SDP is not accepted on this path.
    pub fn handle_tls_signaling(&self, bytes: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        let Ok(message) = parse_message(bytes) else {
            return Vec::new();
        };
        if !message.body.is_empty() {
            return if message.method() == Some(&crate::Method::Invite) {
                vec![Outbound {
                    bytes: crate::message::response_to(&message, 488, "Not Acceptable Here")
                        .into_bytes(),
                    addr: peer,
                }]
            } else {
                Vec::new()
            };
        }
        let method = if message.is_request() {
            message.method().cloned()
        } else {
            crate::cseq_method(&message)
        };
        if !matches!(
            method,
            Some(
                crate::Method::Register
                    | crate::Method::Invite
                    | crate::Method::Options
                    | crate::Method::Ack
                    | crate::Method::Bye
                    | crate::Method::Cancel
            )
        ) || message.header("Replaces").is_some()
            || (method == Some(crate::Method::Invite)
                && message.is_request()
                && message
                    .header("To")
                    .and_then(|to| crate::parameter(to, "tag"))
                    .is_some())
        {
            return Vec::new();
        }
        self.handler.handle_transport(bytes, peer, Transport::Tls)
    }

    /// Use only after constraining SDP to a media address authorized for this leg.
    pub async fn handle_validated_media_udp(
        &self,
        datagram: &[u8],
        peer: SocketAddr,
    ) -> Vec<Outbound> {
        self.handle_validated_media(datagram, peer, Transport::Udp)
            .await
    }

    /// Use only after validating SDES and the configured media address for this TLS peer.
    pub async fn handle_validated_media_tls(
        &self,
        datagram: &[u8],
        peer: SocketAddr,
    ) -> Vec<Outbound> {
        self.handle_validated_media(datagram, peer, Transport::Tls)
            .await
    }

    async fn handle_validated_media(
        &self,
        datagram: &[u8],
        peer: SocketAddr,
        transport: Transport,
    ) -> Vec<Outbound> {
        let Ok(input) = parse_message(datagram) else {
            return Vec::new();
        };
        let mut out = self
            .handler
            .handle_pinned_media(datagram, peer, transport)
            .await;
        // The general SIP relay may fall back to the original SDP on media errors.
        // In this scope, never pass that direct path to either endpoint.
        out.retain(|packet| {
            parse_message(&packet.bytes)
                .is_ok_and(|message| message.body.is_empty() || message.body != input.body)
        });
        out
    }
}
