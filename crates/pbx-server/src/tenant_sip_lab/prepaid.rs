use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use pbx_acd::rate_deck::Rate;
use pbx_api::{PrepaidError, Tenancy};
use pbx_core::model::CallState;
use pbx_sip::tenant::{PendingPrepaidInvite, TenantSip};
use pbx_sip::Outbound;
use serde::Deserialize;
use tracing::warn;
use uuid::Uuid;

const WINDOW_MS: u64 = 1_000;

async fn before_deadline<T>(
    deadline: Option<Instant>,
    operation: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline.into(), operation)
            .await
            .ok(),
        None => Some(operation.await),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PrepaidConfig {
    currency: String,
    credit_reference: Uuid,
    credit_micros: i64,
    rates: Vec<Rate>,
}

#[derive(Clone, Copy)]
struct Call {
    reference: Uuid,
    answered: Option<Instant>,
    authorized_ms: u64,
}

impl Call {
    fn deadline(self) -> Option<Instant> {
        self.answered
            .map(|answer| answer + Duration::from_millis(self.authorized_ms))
    }

    fn elapsed(self, now: Instant) -> Duration {
        self.answered.map_or(Duration::ZERO, |answer| {
            now.saturating_duration_since(answer)
                .min(Duration::from_millis(self.authorized_ms))
        })
    }
}

pub(super) struct Prepaid {
    tenancy: Arc<Tenancy>,
    tenant: String,
    calls: HashMap<String, Call>,
    ended: Vec<(Uuid, Duration)>,
}

impl Prepaid {
    pub(super) async fn load(
        tenancy: Arc<Tenancy>,
        tenant: &str,
        config: &PrepaidConfig,
    ) -> anyhow::Result<Self> {
        tenancy.recover_prepaid_calls(tenant).await?;
        tenancy
            .credit_prepaid(
                tenant,
                &config.currency,
                config.credit_reference,
                config.credit_micros,
            )
            .await?;
        tenancy
            .replace_prepaid_retail_deck(tenant, config.rates.clone())
            .await?;
        Ok(Self {
            tenancy,
            tenant: tenant.to_owned(),
            calls: HashMap::new(),
            ended: Vec::new(),
        })
    }

    pub(super) async fn admit(
        &mut self,
        invite: PendingPrepaidInvite<'_>,
        handler: &TenantSip,
    ) -> Vec<Outbound> {
        let reference = Uuid::now_v7();
        let result = before_deadline(
            self.deadline(),
            self.tenancy.reserve_prepaid_call(
                &self.tenant,
                reference,
                invite.number(),
                SystemTime::now().into(),
                1,
            ),
        )
        .await;
        let Some(result) = result else {
            // A timed-out database operation may have committed before its result was delivered.
            self.ended.push((reference, Duration::ZERO));
            return invite.reject(503, "Prepaid Service Unavailable");
        };
        match result {
            Ok(quote) => {
                let call_id = invite.call_id().to_owned();
                let outbound = invite.admit(reference);
                if self.calls.contains_key(&call_id)
                    || handler.ranked_call_state(&call_id).is_none()
                {
                    self.ended.push((reference, Duration::ZERO));
                } else {
                    self.calls.insert(
                        call_id,
                        Call {
                            reference,
                            answered: None,
                            authorized_ms: quote.authorized_ms,
                        },
                    );
                }
                outbound
            }
            Err(PrepaidError::Insufficient | PrepaidError::NotFound) => {
                invite.reject(402, "Payment Required")
            }
            Err(PrepaidError::NoRetailRate) => invite.reject(403, "Retail Rate Unavailable"),
            Err(error) => {
                warn!(tenant = %self.tenant, %error, "prepaid reservation failed");
                invite.reject(503, "Prepaid Service Unavailable")
            }
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.calls.values().filter_map(|call| call.deadline()).min()
    }

    fn finish(&mut self, id: &str, now: Instant) {
        if let Some(call) = self.calls.remove(id) {
            self.ended.push((call.reference, call.elapsed(now)));
        }
    }

    pub(super) fn expire(&mut self, handler: &TenantSip, now: Instant) -> Vec<Outbound> {
        let expired: Vec<_> = self
            .calls
            .iter()
            .filter(|(_, call)| call.deadline().is_some_and(|deadline| deadline <= now))
            .map(|(id, _)| id.clone())
            .collect();
        let mut outbound = Vec::new();
        for id in expired {
            outbound.extend(handler.end_ranked_call(&id));
            self.finish(&id, now);
        }
        outbound
    }

    pub(super) async fn observe(
        &mut self,
        handler: &TenantSip,
        id: &str,
        checkpoint: bool,
    ) -> Vec<Outbound> {
        let Some(call) = self.calls.get(id).copied() else {
            return Vec::new();
        };
        let now = Instant::now();
        match handler.ranked_call_state(id) {
            None | Some(CallState::Terminated) => self.finish(id, now),
            Some(CallState::Established) if call.answered.is_none() || checkpoint => {
                if call.deadline().is_some_and(|deadline| deadline <= now) {
                    let outbound = handler.end_ranked_call(id);
                    self.finish(id, now);
                    return outbound;
                }
                let elapsed = call.elapsed(now).as_millis() as u64;
                let result = before_deadline(
                    self.deadline(),
                    self.tenancy.advance_prepaid_call(
                        &self.tenant,
                        call.reference,
                        elapsed,
                        elapsed + WINDOW_MS,
                    ),
                )
                .await;
                match result {
                    Some(Ok(quote)) => {
                        if let Some(call) = self.calls.get_mut(id) {
                            call.authorized_ms = quote.authorized_ms;
                            call.answered.get_or_insert_with(Instant::now);
                        }
                    }
                    failed => {
                        if let Some(Err(error)) = failed {
                            warn!(tenant = %self.tenant, %error, "prepaid authorization extension failed");
                        }
                        let outbound = handler.end_ranked_call(id);
                        self.finish(id, Instant::now());
                        return outbound;
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    pub(super) async fn checkpoint(&mut self, handler: &TenantSip) -> Vec<Outbound> {
        let ids: Vec<_> = self.calls.keys().cloned().collect();
        let mut outbound = Vec::new();
        for id in ids {
            outbound.extend(self.observe(handler, &id, true).await);
        }
        outbound
    }

    pub(super) async fn settle(&mut self) {
        while let Some((reference, elapsed)) = self.ended.pop() {
            match before_deadline(
                self.deadline(),
                self.tenancy
                    .settle_prepaid_call(&self.tenant, reference, elapsed),
            )
            .await
            {
                Some(Ok(_) | Err(PrepaidError::NotFound)) => {}
                Some(Err(error)) => {
                    warn!(tenant = %self.tenant, %error, "prepaid settlement deferred to recovery")
                }
                None => {
                    self.ended.push((reference, elapsed));
                    break;
                }
            }
        }
    }
}
