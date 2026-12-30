use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use pbx_acd::rate_deck::{Rate, RateDeck};
use pbx_api::{PostpaidError, PostpaidPolicy, PrepaidError, Tenancy, WholesaleCostBasis};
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PostpaidConfig {
    currency: String,
    minor_digits: u8,
    tax_basis_points: u16,
    limit_minor: i64,
    rates: Vec<Rate>,
}

enum Mode {
    Prepaid,
    Postpaid { currency: String, retail: RateDeck },
}

enum Decline {
    Credit,
    NoRate,
    Store(anyhow::Error),
}

enum Settlement {
    Done,
    AwaitingCdr,
    Failed(anyhow::Error),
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

pub(super) struct Billing {
    tenancy: Arc<Tenancy>,
    tenant: String,
    mode: Mode,
    calls: HashMap<String, Call>,
    ended: Vec<(Uuid, Duration)>,
}

impl Billing {
    pub(super) async fn load_prepaid(
        tenancy: Arc<Tenancy>,
        tenant: &str,
        config: &PrepaidConfig,
    ) -> anyhow::Result<Self> {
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
        Ok(Self::new(tenancy, tenant, Mode::Prepaid))
    }

    pub(super) async fn load_postpaid(
        tenancy: Arc<Tenancy>,
        tenant: &str,
        config: &PostpaidConfig,
    ) -> anyhow::Result<Self> {
        let policy = PostpaidPolicy::new(config.minor_digits, config.tax_basis_points)?;
        if config.rates.len() > 4096
            || config.rates.iter().any(|rate| {
                !rate.currency.eq_ignore_ascii_case(&config.currency)
                    || rate.micros_per_minute == 0
                    || i64::try_from(rate.micros_per_minute).is_err()
            })
        {
            anyhow::bail!("invalid lab postpaid retail deck");
        }
        let retail = RateDeck::new(config.rates.iter().cloned())?;
        tenancy
            .configure_postpaid(tenant, &config.currency, policy, config.limit_minor)
            .await?;
        Ok(Self::new(
            tenancy,
            tenant,
            Mode::Postpaid {
                currency: config.currency.clone(),
                retail,
            },
        ))
    }

    fn new(tenancy: Arc<Tenancy>, tenant: &str, mode: Mode) -> Self {
        Self {
            tenancy,
            tenant: tenant.to_owned(),
            mode,
            calls: HashMap::new(),
            ended: Vec::new(),
        }
    }

    pub(super) async fn recover(&self) -> anyhow::Result<()> {
        self.tenancy.recover_prepaid_calls(&self.tenant).await?;
        self.tenancy.recover_postpaid_calls(&self.tenant).await?;
        Ok(())
    }

    async fn reserve(&self, reference: Uuid, number: &str) -> Result<u64, Decline> {
        match &self.mode {
            Mode::Prepaid => self
                .tenancy
                .reserve_prepaid_call(&self.tenant, reference, number, SystemTime::now().into(), 1)
                .await
                .map(|quote| quote.authorized_ms)
                .map_err(|err| match err {
                    PrepaidError::Insufficient | PrepaidError::NotFound => Decline::Credit,
                    PrepaidError::NoRetailRate => Decline::NoRate,
                    other => Decline::Store(other.into()),
                }),
            Mode::Postpaid { currency, retail } => {
                let rate = retail
                    .lookup(number, currency, SystemTime::now().into())
                    .ok()
                    .flatten()
                    .ok_or(Decline::NoRate)?;
                self.tenancy
                    .reserve_postpaid_call(
                        &self.tenant,
                        currency,
                        reference,
                        rate.micros_per_minute,
                    )
                    .await
                    .map_err(|err| match err {
                        PostpaidError::CreditLimit | PostpaidError::NotFound => Decline::Credit,
                        other => Decline::Store(other.into()),
                    })
            }
        }
    }

    async fn advance(&self, reference: Uuid, elapsed: u64) -> anyhow::Result<u64> {
        match self.mode {
            Mode::Prepaid => Ok(self
                .tenancy
                .advance_prepaid_call(&self.tenant, reference, elapsed, elapsed + WINDOW_MS)
                .await?
                .authorized_ms),
            Mode::Postpaid { .. } => Ok(self
                .tenancy
                .advance_postpaid_call(&self.tenant, reference, elapsed, elapsed + WINDOW_MS)
                .await?),
        }
    }

    async fn finish_entry(&self, reference: Uuid, elapsed: Duration) -> Settlement {
        match self.mode {
            Mode::Prepaid => match self
                .tenancy
                .settle_prepaid_call(&self.tenant, reference, elapsed)
                .await
            {
                Ok(_) | Err(PrepaidError::NotFound) => Settlement::Done,
                Err(error) => Settlement::Failed(error.into()),
            },
            Mode::Postpaid { .. } => match self
                .tenancy
                .finish_postpaid_call(&self.tenant, reference, elapsed.as_millis() as u64)
                .await
            {
                Ok(()) | Err(PostpaidError::NotFound) => Settlement::Done,
                Err(PostpaidError::CdrNotClosed) => Settlement::AwaitingCdr,
                Err(error) => Settlement::Failed(error.into()),
            },
        }
    }

    pub(super) async fn admit(
        &mut self,
        invite: PendingPrepaidInvite<'_>,
        handler: &TenantSip,
    ) -> Vec<Outbound> {
        let reference = Uuid::now_v7();
        let result =
            before_deadline(self.deadline(), self.reserve(reference, invite.number())).await;
        let Some(result) = result else {
            // A timed-out database operation may have committed before its result was delivered.
            self.ended.push((reference, Duration::ZERO));
            return invite.reject(503, "Billing Service Unavailable");
        };
        match result {
            Ok(authorized_ms) => {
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
                            authorized_ms,
                        },
                    );
                }
                outbound
            }
            Err(Decline::Credit) => invite.reject(402, "Payment Required"),
            Err(Decline::NoRate) => invite.reject(403, "Retail Rate Unavailable"),
            Err(Decline::Store(error)) => {
                warn!(tenant = %self.tenant, %error, "billing reservation failed");
                invite.reject(503, "Billing Service Unavailable")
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
                if call.answered.is_none() {
                    if let Some(rate) = handler.answered_carrier_rate(id) {
                        let cost = WholesaleCostBasis {
                            carrier: rate.carrier,
                            currency: rate.currency,
                            micros_per_minute: rate.micros_per_minute,
                        };
                        match before_deadline(
                            self.deadline(),
                            self.tenancy.pin_wholesale_cost_basis(
                                &self.tenant,
                                call.reference,
                                &cost,
                            ),
                        )
                        .await
                        {
                            Some(Ok(())) => {}
                            Some(Err(error)) => {
                                warn!(tenant = %self.tenant, %error, "could not pin carrier cost basis")
                            }
                            None => {
                                warn!(tenant = %self.tenant, "carrier cost basis journal exceeded the billing deadline")
                            }
                        }
                    }
                }
                let elapsed = call.elapsed(now).as_millis() as u64;
                let result =
                    before_deadline(self.deadline(), self.advance(call.reference, elapsed)).await;
                match result {
                    Some(Ok(authorized_ms)) => {
                        if let Some(call) = self.calls.get_mut(id) {
                            call.authorized_ms = authorized_ms;
                            call.answered.get_or_insert_with(Instant::now);
                        }
                    }
                    failed => {
                        if let Some(Err(error)) = failed {
                            warn!(tenant = %self.tenant, %error, "billing authorization extension failed");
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
        for (reference, elapsed) in std::mem::take(&mut self.ended) {
            match before_deadline(self.deadline(), self.finish_entry(reference, elapsed)).await {
                Some(Settlement::Done) => {}
                Some(Settlement::Failed(error)) => {
                    warn!(tenant = %self.tenant, %error, "billing settlement deferred to recovery")
                }
                Some(Settlement::AwaitingCdr) | None => self.ended.push((reference, elapsed)),
            }
        }
    }
}
