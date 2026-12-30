use std::collections::BTreeMap;
use std::time::Duration;

use uuid::Uuid;

use super::{Tenancy, WholesaleCostBasis, WholesaleCostError};
use crate::prepaid_charge_micros;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BilledDuration {
    pub elapsed: Duration,
    pub from_checkpoint: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarginStatus {
    Reconciled,
    AmbiguousBilling,
    PendingSettlement,
    MissingDuration,
    MissingCarrierCost,
    CurrencyMismatch,
    CostOverflow,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MarginLine {
    pub cdr_id: Uuid,
    pub call_id: String,
    pub ended_ms: i64,
    pub interrupted: bool,
    pub duration: Option<BilledDuration>,
    pub retail_currency: Option<String>,
    pub retail_micros: Option<i64>,
    pub wholesale_basis: Option<WholesaleCostBasis>,
    pub wholesale_micros: Option<i64>,
    pub margin_micros: Option<i64>,
    pub status: MarginStatus,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct MarginTotals {
    pub currency: String,
    pub reconciled_calls: usize,
    pub retail_micros: i128,
    pub wholesale_micros: i128,
    pub margin_micros: i128,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MarginReport {
    pub calls: Vec<MarginLine>,
    pub totals: Vec<MarginTotals>,
    pub unreconciled_calls: usize,
}

type Row = (
    String,
    String,
    i64,
    bool,
    bool,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<bool>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

impl Tenancy {
    /// Reports closed, billed tenant CDRs whose end falls in `[from_ms, until_ms)`.
    /// Refuses oversized reports instead of returning truncated totals.
    pub async fn wholesale_margin_report(
        &self,
        tenant: &str,
        from_ms: i64,
        until_ms: i64,
        max_calls: u16,
    ) -> Result<MarginReport, WholesaleCostError> {
        if from_ms < 0 || from_ms >= until_ms || !(1..=1000).contains(&max_calls) {
            return Err(WholesaleCostError::Invalid);
        }
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT c.id, c.call_id, c.ended_ms, c.answered_ms IS NOT NULL, i.id IS NOT NULL,
                    pa.currency, p.charged_micros, oa.currency, o.charged_micros,
                    d.seconds, d.nanos, d.from_checkpoint, w.carrier, w.currency, w.micros_per_minute
             FROM console_tenant_cdrs c
             LEFT JOIN console_tenant_interrupted_calls i ON i.tenant_id = c.tenant_id AND i.id = c.id
             LEFT JOIN console_prepaid_reservations p ON p.tenant_id = c.tenant_id AND p.reference = c.id
             LEFT JOIN console_prepaid_accounts pa ON pa.tenant_id = p.tenant_id
             LEFT JOIN console_postpaid_reservations o ON o.tenant_id = c.tenant_id AND o.reference = c.id
             LEFT JOIN console_postpaid_accounts oa ON oa.tenant_id = o.tenant_id
             LEFT JOIN console_wholesale_billed_duration d ON d.tenant_id = c.tenant_id AND d.reference = c.id
             LEFT JOIN console_wholesale_cost_basis w ON w.tenant_id = c.tenant_id AND w.reference = c.id
             WHERE c.tenant_id = ? AND c.ended_ms > 0 AND c.ended_ms >= ? AND c.ended_ms < ?
               AND (p.reference IS NOT NULL OR o.reference IS NOT NULL)
             ORDER BY c.ended_ms, c.id LIMIT ?",
        )
        .bind(tenant).bind(from_ms).bind(until_ms).bind(i64::from(max_calls) + 1)
        .fetch_all(&self.db).await?;
        if rows.len() > usize::from(max_calls) {
            return Err(WholesaleCostError::ReportLimit);
        }
        let mut totals = BTreeMap::<String, MarginTotals>::new();
        let mut unreconciled_calls = 0;
        let mut calls = Vec::with_capacity(rows.len());
        for row in rows {
            let line = margin_line(row)?;
            match (
                line.margin_micros,
                line.retail_currency.as_ref(),
                line.retail_micros,
                line.wholesale_micros,
            ) {
                (Some(margin), Some(currency), Some(retail), Some(wholesale)) => {
                    let total = totals
                        .entry(currency.clone())
                        .or_insert_with(|| MarginTotals {
                            currency: currency.clone(),
                            ..Default::default()
                        });
                    total.reconciled_calls += 1;
                    total.retail_micros += i128::from(retail);
                    total.wholesale_micros += i128::from(wholesale);
                    total.margin_micros += i128::from(margin);
                }
                _ => unreconciled_calls += 1,
            }
            calls.push(line);
        }
        Ok(MarginReport {
            calls,
            totals: totals.into_values().collect(),
            unreconciled_calls,
        })
    }
}

fn margin_line(row: Row) -> Result<MarginLine, WholesaleCostError> {
    let (
        id,
        call_id,
        ended_ms,
        answered,
        interrupted,
        prepaid,
        prepaid_charge,
        postpaid,
        postpaid_charge,
        seconds,
        nanos,
        from_checkpoint,
        carrier,
        wholesale_currency,
        rate,
    ) = row;
    let cdr_id = Uuid::parse_str(&id).map_err(|_| WholesaleCostError::Invalid)?;
    let duration = match (seconds, nanos, from_checkpoint) {
        (Some(seconds), Some(nanos), Some(from_checkpoint)) => Some(BilledDuration {
            elapsed: Duration::new(
                u64::try_from(seconds).map_err(|_| WholesaleCostError::Invalid)?,
                u32::try_from(nanos).map_err(|_| WholesaleCostError::Invalid)?,
            ),
            from_checkpoint,
        }),
        _ => None,
    };
    let wholesale_basis = match (carrier, wholesale_currency, rate) {
        (Some(carrier), Some(currency), Some(rate)) => Some(WholesaleCostBasis {
            carrier,
            currency,
            micros_per_minute: u64::try_from(rate).map_err(|_| WholesaleCostError::Invalid)?,
        }),
        _ => None,
    };
    let ambiguous = prepaid.is_some() && postpaid.is_some();
    let (retail_currency, retail_micros) = if ambiguous {
        (None, None)
    } else if prepaid.is_some() {
        (prepaid, prepaid_charge)
    } else {
        (postpaid, postpaid_charge)
    };
    let no_answer = !answered
        && duration.is_some_and(|time| time.elapsed.is_zero())
        && retail_micros == Some(0)
        && wholesale_basis.is_none();
    let wholesale_micros = if no_answer {
        Some(0)
    } else {
        wholesale_basis
            .as_ref()
            .zip(duration)
            .and_then(|(cost, time)| prepaid_charge_micros(cost.micros_per_minute, time.elapsed))
    };
    let status = if ambiguous {
        MarginStatus::AmbiguousBilling
    } else if retail_micros.is_none() || retail_currency.is_none() {
        MarginStatus::PendingSettlement
    } else if duration.is_none() {
        MarginStatus::MissingDuration
    } else if !no_answer && wholesale_basis.is_none() {
        MarginStatus::MissingCarrierCost
    } else if wholesale_basis
        .as_ref()
        .is_some_and(|basis| Some(&basis.currency) != retail_currency.as_ref())
    {
        MarginStatus::CurrencyMismatch
    } else if wholesale_micros.is_none() {
        MarginStatus::CostOverflow
    } else {
        MarginStatus::Reconciled
    };
    let margin_micros = (status == MarginStatus::Reconciled)
        .then(|| {
            retail_micros
                .zip(wholesale_micros)
                .and_then(|(retail, cost)| retail.checked_sub(cost))
        })
        .flatten();
    Ok(MarginLine {
        cdr_id,
        call_id,
        ended_ms,
        interrupted,
        duration,
        retail_currency,
        retail_micros,
        wholesale_basis,
        wholesale_micros,
        margin_micros,
        status,
    })
}
#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::*;
    use crate::{PostpaidPolicy, TenancyConfig, TenantCdr};

    #[tokio::test]
    async fn wholesale_margin_report_reconciles_net_usage_and_marks_missing_or_mismatched_costs() {
        let dir = std::env::temp_dir().join(format!("rusterisk-margin-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let tenancy = Tenancy::open(&TenancyConfig {
            state_path: dir.join("tenants.sqlite"),
            platform_subjects: vec!["test-operator".into()],
        })
        .await
        .unwrap();
        let writer = tenancy.lock_sip_writer().unwrap();
        sqlx::query(
            "INSERT INTO console_tenants (id, name) VALUES ('alpha', 'Alpha'), ('beta', 'Beta')",
        )
        .execute(&tenancy.db)
        .await
        .unwrap();
        for tenant in ["alpha", "beta"] {
            tenancy
                .configure_postpaid(
                    tenant,
                    "USD",
                    PostpaidPolicy::new(6, 1000).unwrap(),
                    1_000_000,
                )
                .await
                .unwrap();
        }
        let month = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        let end = month.timestamp_millis() + 1_000;
        let usd = WholesaleCostBasis {
            carrier: "alternate".into(),
            currency: "USD".into(),
            micros_per_minute: 600_000,
        };
        let eur = WholesaleCostBasis {
            currency: "EUR".into(),
            ..usd.clone()
        };
        let mut ids = Vec::new();
        for (index, (basis, recovered)) in [
            (Some(&usd), false),
            (None, false),
            (Some(&eur), false),
            (Some(&usd), true),
        ]
        .into_iter()
        .enumerate()
        {
            let id = Uuid::now_v7();
            ids.push(id);
            tenancy
                .reserve_postpaid_call("alpha", "USD", id, 1_200_000)
                .await
                .unwrap();
            tenancy
                .advance_postpaid_call("alpha", id, 0, 500)
                .await
                .unwrap();
            if let Some(basis) = basis {
                tenancy
                    .pin_wholesale_cost_basis("alpha", id, basis)
                    .await
                    .unwrap();
            }
            tenancy
                .save_cdr(
                    "alpha",
                    &TenantCdr {
                        id: id.to_string(),
                        call_id: format!("call-{index}"),
                        source: "1002".into(),
                        destination: "1234".into(),
                        started_ms: end - 900,
                        answered_ms: Some(end - 875),
                        ended_ms: if recovered { 0 } else { end + index as i64 },
                    },
                )
                .await
                .unwrap();
            if recovered {
                tenancy
                    .advance_postpaid_call("alpha", id, 100, 500)
                    .await
                    .unwrap();
            } else {
                tenancy
                    .finish_postpaid_call("alpha", id, 500)
                    .await
                    .unwrap();
            }
        }
        tenancy.recover_calls("alpha", end + 3).await.unwrap();
        tenancy.recover_postpaid_calls("alpha").await.unwrap();
        let id = ids[0];
        tenancy
            .reserve_postpaid("beta", "USD", id, 10_000)
            .await
            .unwrap();
        tenancy
            .save_cdr(
                "beta",
                &TenantCdr {
                    id: id.to_string(),
                    call_id: "same-id".into(),
                    source: "1002".into(),
                    destination: "1234".into(),
                    started_ms: end - 900,
                    answered_ms: Some(end - 875),
                    ended_ms: end,
                },
            )
            .await
            .unwrap();
        tenancy.settle_postpaid("beta", id, 10_000).await.unwrap();

        let invoice = tenancy
            .issue_postpaid_invoice(
                "alpha",
                month.date_naive(),
                Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(invoice.totals.tax_minor, 3_200);
        let report = tenancy
            .wholesale_margin_report("alpha", end, end + 4, 4)
            .await
            .unwrap();
        assert_eq!(
            report
                .calls
                .iter()
                .map(|call| call.cdr_id)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(report.calls[0].retail_micros, Some(10_000));
        assert_eq!(report.calls[0].margin_micros, Some(5_000));
        assert_eq!(report.calls[1].status, MarginStatus::MissingCarrierCost);
        assert_eq!(report.calls[1].wholesale_micros, None);
        assert_eq!(report.calls[2].status, MarginStatus::CurrencyMismatch);
        assert_eq!(report.calls[2].wholesale_micros, Some(5_000));
        assert_eq!(report.calls[2].margin_micros, None);
        assert!(report.calls[3].interrupted);
        assert_eq!(
            report.calls[3].duration,
            Some(BilledDuration {
                elapsed: Duration::from_millis(100),
                from_checkpoint: true
            })
        );
        assert_eq!(
            report.totals,
            vec![MarginTotals {
                currency: "USD".into(),
                reconciled_calls: 2,
                retail_micros: 12_000,
                wholesale_micros: 6_000,
                margin_micros: 6_000
            }]
        );
        assert_eq!(report.unreconciled_calls, 2);
        assert!(matches!(
            tenancy
                .wholesale_margin_report("alpha", end, end + 4, 3)
                .await,
            Err(WholesaleCostError::ReportLimit)
        ));
        assert_eq!(
            tenancy
                .wholesale_margin_report("alpha", end, end + 3, 3)
                .await
                .unwrap()
                .calls
                .len(),
            3
        );
        let beta = tenancy
            .wholesale_margin_report("beta", end, end + 4, 4)
            .await
            .unwrap();
        assert_eq!(beta.calls.len(), 1);
        assert_eq!(beta.calls[0].status, MarginStatus::MissingDuration);
        assert!(beta.calls[0].wholesale_basis.is_none());
        assert!(beta.totals.is_empty());
        tenancy.db.close().await;
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
