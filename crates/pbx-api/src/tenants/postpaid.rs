use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use super::Tenancy;

mod calls;
mod invoice;
pub use invoice::{PostpaidInvoice, PostpaidInvoiceItem};

#[derive(Debug, thiserror::Error)]
pub enum PostpaidError {
    #[error("invalid postpaid currency, tax policy, amount, or reference")]
    Invalid,
    #[error("postpaid tenant, account, or reservation not found")]
    NotFound,
    #[error("postpaid reference or account policy conflicts with stored terms")]
    Conflict,
    #[error("postpaid credit limit exceeded")]
    CreditLimit,
    #[error("postpaid settlement exceeds its reservation")]
    ExceedsReservation,
    #[error("postpaid usage requires an answered, closed tenant CDR")]
    CdrNotClosed,
    #[error("postpaid billing month is not closed")]
    PeriodOpen,
    #[error("postpaid store unavailable: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostpaidPolicy {
    minor_digits: u8,
    tax_basis_points: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostpaidTotals {
    pub subtotal_minor: i64,
    pub tax_minor: i64,
    pub total_minor: i64,
}

impl PostpaidPolicy {
    pub fn new(minor_digits: u8, tax_basis_points: u16) -> Result<Self, PostpaidError> {
        if minor_digits > 6 || tax_basis_points > 10_000 {
            return Err(PostpaidError::Invalid);
        }
        Ok(Self {
            minor_digits,
            tax_basis_points,
        })
    }

    pub fn minor_digits(self) -> u8 {
        self.minor_digits
    }

    pub fn tax_basis_points(self) -> u16 {
        self.tax_basis_points
    }

    fn micros_per_minor(self) -> u128 {
        10_u128.pow(u32::from(6 - self.minor_digits))
    }

    pub fn invoice_totals(self, net_micros: i64) -> Result<PostpaidTotals, PostpaidError> {
        let net = u128::try_from(net_micros).map_err(|_| PostpaidError::Invalid)?;
        let unit = self.micros_per_minor();
        let subtotal = (net + unit / 2) / unit;
        let tax = (subtotal * u128::from(self.tax_basis_points) + 5_000) / 10_000;
        Ok(PostpaidTotals {
            subtotal_minor: minor(subtotal)?,
            tax_minor: minor(tax)?,
            total_minor: minor(subtotal + tax)?,
        })
    }

    fn hold_minor(self, net_micros: i64) -> Result<i64, PostpaidError> {
        let net = u128::try_from(net_micros).map_err(|_| PostpaidError::Invalid)?;
        // Bound the marginal increase in a rounded invoice even if existing usage is just below a rounding boundary.
        let subtotal = net.div_ceil(self.micros_per_minor());
        let tax = (subtotal * u128::from(self.tax_basis_points)).div_ceil(10_000);
        minor(subtotal + tax)
    }
}

fn minor(value: u128) -> Result<i64, PostpaidError> {
    i64::try_from(value).map_err(|_| PostpaidError::Invalid)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostpaidCredit {
    pub currency: String,
    pub policy: PostpaidPolicy,
    pub limit_minor: i64,
    pub reserved_minor: i64,
    pub unbilled_micros: i64,
    pub unbilled_minor: i64,
    pub unpaid_minor: i64,
}

impl PostpaidCredit {
    pub fn exposure_minor(&self) -> Result<i64, PostpaidError> {
        self.reserved_minor
            .checked_add(self.unbilled_minor)
            .and_then(|total| total.checked_add(self.unpaid_minor))
            .ok_or(PostpaidError::Invalid)
    }
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_accounts (
            tenant_id TEXT PRIMARY KEY NOT NULL REFERENCES console_tenants(id),
            currency TEXT NOT NULL,
            minor_digits INTEGER NOT NULL CHECK (minor_digits BETWEEN 0 AND 6),
            tax_basis_points INTEGER NOT NULL CHECK (tax_basis_points BETWEEN 0 AND 10000),
            limit_minor INTEGER NOT NULL CHECK (limit_minor >= 0),
            reserved_minor INTEGER NOT NULL DEFAULT 0 CHECK (reserved_minor >= 0),
            unpaid_minor INTEGER NOT NULL DEFAULT 0 CHECK (unpaid_minor >= 0))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_reservations (
            tenant_id TEXT NOT NULL REFERENCES console_postpaid_accounts(tenant_id),
            reference TEXT NOT NULL,
            reserved_micros INTEGER NOT NULL CHECK (reserved_micros > 0),
            held_minor INTEGER NOT NULL CHECK (held_minor > 0),
            charged_micros INTEGER CHECK (charged_micros BETWEEN 0 AND reserved_micros),
            PRIMARY KEY (tenant_id, reference))",
    )
    .execute(db)
    .await?;
    invoice::migrate(db).await?;
    calls::migrate(db).await
}

pub(super) async fn account<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    tenant: &str,
) -> Result<Option<PostpaidCredit>, PostpaidError> {
    let row: Option<(String, u8, u16, i64, i64, i64, i64, i64)> = sqlx::query_as(
        "SELECT a.currency, a.minor_digits, a.tax_basis_points, a.limit_minor, a.reserved_minor,
                COALESCE(SUM(p.net_micros), 0), COALESCE(SUM(p.gross_minor), 0), a.unpaid_minor
         FROM console_postpaid_accounts a
         LEFT JOIN console_postpaid_periods p ON p.tenant_id = a.tenant_id AND NOT EXISTS (
             SELECT 1 FROM console_postpaid_invoices i WHERE i.tenant_id = p.tenant_id AND i.period_ms = p.period_ms)
         WHERE a.tenant_id = ? GROUP BY a.tenant_id",
    )
    .bind(tenant)
    .fetch_optional(db)
    .await?;
    let Some((
        currency,
        digits,
        tax,
        limit_minor,
        reserved_minor,
        unbilled_micros,
        unbilled_minor,
        unpaid_minor,
    )) = row
    else {
        return Ok(None);
    };
    Ok(Some(PostpaidCredit {
        currency,
        policy: PostpaidPolicy::new(digits, tax)?,
        limit_minor,
        reserved_minor,
        unbilled_micros,
        unbilled_minor,
        unpaid_minor,
    }))
}

async fn reservation(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
) -> Result<Option<(i64, i64, Option<i64>)>, sqlx::Error> {
    sqlx::query_as("SELECT reserved_micros, held_minor, charged_micros FROM console_postpaid_reservations WHERE tenant_id = ? AND reference = ?")
        .bind(tenant).bind(reference).fetch_optional(&mut **tx).await
}

async fn reserve_hold(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    net_micros: i64,
    credit: &PostpaidCredit,
) -> Result<(), PostpaidError> {
    let hold = credit.policy.hold_minor(net_micros)?;
    if hold > credit.limit_minor - credit.exposure_minor()? {
        return Err(PostpaidError::CreditLimit);
    }
    sqlx::query("INSERT INTO console_postpaid_reservations (tenant_id, reference, reserved_micros, held_minor) VALUES (?, ?, ?, ?)")
        .bind(tenant).bind(reference).bind(net_micros).bind(hold).execute(&mut **tx).await?;
    sqlx::query("UPDATE console_postpaid_accounts SET reserved_minor = reserved_minor + ? WHERE tenant_id = ?")
        .bind(hold).bind(tenant).execute(&mut **tx).await?;
    Ok(())
}

impl Tenancy {
    pub async fn postpaid_credit(
        &self,
        tenant: &str,
    ) -> Result<Option<PostpaidCredit>, PostpaidError> {
        account(&self.db, tenant).await
    }

    /// Sets the limit for a trusted lab account. Currency and tax policy remain fixed once provisioned.
    pub async fn configure_postpaid(
        &self,
        tenant: &str,
        currency: &str,
        policy: PostpaidPolicy,
        limit_minor: i64,
    ) -> Result<(), PostpaidError> {
        if currency.len() != 3
            || !currency.bytes().all(|byte| byte.is_ascii_uppercase())
            || limit_minor < 0
        {
            return Err(PostpaidError::Invalid);
        }
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(existing) = account(&mut *tx, tenant).await? {
            if existing.currency != currency || existing.policy != policy {
                return Err(PostpaidError::Conflict);
            }
            if limit_minor < existing.exposure_minor()? {
                return Err(PostpaidError::CreditLimit);
            }
            sqlx::query("UPDATE console_postpaid_accounts SET limit_minor = ? WHERE tenant_id = ?")
                .bind(limit_minor)
                .bind(tenant)
                .execute(&mut *tx)
                .await?;
        } else {
            let inserted = sqlx::query(
                "INSERT INTO console_postpaid_accounts (tenant_id, currency, minor_digits, tax_basis_points, limit_minor)
                 SELECT id, ?, ?, ?, ? FROM console_tenants WHERE id = ?",
            )
            .bind(currency).bind(i64::from(policy.minor_digits)).bind(i64::from(policy.tax_basis_points))
            .bind(limit_minor).bind(tenant).execute(&mut *tx).await?;
            if inserted.rows_affected() == 0 {
                return Err(PostpaidError::NotFound);
            }
        }
        tx.commit().await?;
        Ok(())
    }

    /// Reserves a caller-calculated net ceiling in micro-units, including a conservative tax allowance in exposure.
    pub async fn reserve_postpaid(
        &self,
        tenant: &str,
        currency: &str,
        reference: Uuid,
        max_net_micros: i64,
    ) -> Result<(), PostpaidError> {
        if reference.is_nil() || max_net_micros <= 0 {
            return Err(PostpaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let credit = account(&mut *tx, tenant)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        if credit.currency != currency {
            return Err(PostpaidError::Conflict);
        }
        if let Some((reserved, _, charged)) = reservation(&mut tx, tenant, &reference).await? {
            return if charged.is_none() && reserved == max_net_micros {
                Ok(())
            } else {
                Err(PostpaidError::Conflict)
            };
        }
        reserve_hold(&mut tx, tenant, &reference, max_net_micros, &credit).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Moves the final net charge to unbilled usage and releases the hold once. Zero is an uncharged call.
    pub async fn settle_postpaid(
        &self,
        tenant: &str,
        reference: Uuid,
        net_micros: i64,
    ) -> Result<(), PostpaidError> {
        if reference.is_nil() || net_micros < 0 {
            return Err(PostpaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let (reserved, hold, charged) = reservation(&mut tx, tenant, &reference)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        if let Some(charged) = charged {
            return if charged == net_micros {
                Ok(())
            } else {
                Err(PostpaidError::Conflict)
            };
        }
        if net_micros > reserved {
            return Err(PostpaidError::ExceedsReservation);
        }
        calls::validate_settlement(&mut tx, tenant, &reference, net_micros).await?;
        if net_micros > 0 {
            let credit = account(&mut *tx, tenant)
                .await?
                .ok_or(PostpaidError::NotFound)?;
            invoice::record_usage(&mut tx, tenant, &reference, credit.policy, net_micros).await?;
        }
        sqlx::query("UPDATE console_postpaid_reservations SET charged_micros = ? WHERE tenant_id = ? AND reference = ?")
            .bind(net_micros).bind(tenant).bind(&reference).execute(&mut *tx).await?;
        sqlx::query("UPDATE console_postpaid_accounts SET reserved_minor = reserved_minor - ? WHERE tenant_id = ?")
            .bind(hold).bind(tenant).execute(&mut *tx).await?;
        let credit = account(&mut *tx, tenant)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        if credit.exposure_minor()? > credit.limit_minor {
            return Err(PostpaidError::CreditLimit);
        }
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{TenancyConfig, TenantCdr};

    async fn closed_cdr(tenancy: &Tenancy, tenant: &str, id: Uuid, ended_ms: i64) {
        tenancy
            .save_cdr(
                tenant,
                &TenantCdr {
                    id: id.to_string(),
                    call_id: id.to_string(),
                    source: "1001".into(),
                    destination: "1234".into(),
                    started_ms: ended_ms - 100,
                    answered_ms: Some(ended_ms - 50),
                    ended_ms,
                },
            )
            .await
            .unwrap();
    }

    #[test]
    fn postpaid_rounds_subtotal_and_tax_at_invoice_scope() {
        let policy = PostpaidPolicy::new(2, 2500).unwrap();
        assert_eq!(
            policy.invoice_totals(15_000).unwrap(),
            PostpaidTotals {
                subtotal_minor: 2,
                tax_minor: 1,
                total_minor: 3
            }
        );
        assert_eq!(policy.invoice_totals(7_499 + 7_499).unwrap().total_minor, 1);
        assert_eq!(
            PostpaidPolicy::new(0, 0)
                .unwrap()
                .invoice_totals(990_000)
                .unwrap()
                .total_minor,
            1
        );
        assert!(policy.invoice_totals(-1).is_err());
        assert!(PostpaidPolicy::new(7, 0).is_err());
        assert!(PostpaidPolicy::new(2, 10_001).is_err());
        assert!(PostpaidPolicy::new(6, 10_000)
            .unwrap()
            .invoice_totals(i64::MAX)
            .is_err());
        let before = policy.invoice_totals(14_999).unwrap().total_minor;
        let after = policy.invoice_totals(15_000).unwrap().total_minor;
        assert!(after - before <= policy.hold_minor(1).unwrap());
    }

    #[tokio::test]
    async fn postpaid_invoices_are_immutable_cdr_linked_and_preserve_exposure_until_settlement() {
        use chrono::{NaiveDate, TimeZone, Utc};

        let dir = std::env::temp_dir().join(format!("rusterisk-invoice-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let config = TenancyConfig {
            state_path: dir.join("tenants.sqlite"),
            platform_subjects: vec!["test-operator".into()],
        };
        let tenancy = Tenancy::open(&config).await.unwrap();
        sqlx::query(
            "INSERT INTO console_tenants (id, name) VALUES ('alpha', 'Alpha'), ('beta', 'Beta')",
        )
        .execute(&tenancy.db)
        .await
        .unwrap();
        let policy = PostpaidPolicy::new(2, 2500).unwrap();
        for tenant in ["alpha", "beta"] {
            tenancy
                .configure_postpaid(tenant, "USD", policy, 100)
                .await
                .unwrap();
        }
        let january = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        let february = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let feb_start = Utc.with_ymd_and_hms(2026, 2, 1, 0, 0, 0).unwrap();
        let march_start = Utc.with_ymd_and_hms(2026, 3, 1, 0, 0, 0).unwrap();
        let (jan_call, feb_call, late_jan) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let jan_end = feb_start.timestamp_millis() - 1;
        for (id, ended) in [
            (jan_call, jan_end),
            (feb_call, feb_start.timestamp_millis()),
        ] {
            tenancy
                .reserve_postpaid("alpha", "USD", id, 15_000)
                .await
                .unwrap();
            closed_cdr(&tenancy, "alpha", id, ended).await;
            tenancy.settle_postpaid("alpha", id, 15_000).await.unwrap();
        }
        let open_month = feb_start - chrono::TimeDelta::milliseconds(1);
        assert!(matches!(
            tenancy
                .issue_postpaid_invoice("alpha", january, open_month)
                .await,
            Err(PostpaidError::PeriodOpen)
        ));
        assert!(matches!(
            tenancy
                .issue_postpaid_invoice("beta", january, feb_start)
                .await,
            Err(PostpaidError::NotFound)
        ));
        assert_eq!(
            tenancy
                .postpaid_credit("alpha")
                .await
                .unwrap()
                .unwrap()
                .exposure_minor()
                .unwrap(),
            6
        );
        let (issued, replay) = tokio::join!(
            tenancy.issue_postpaid_invoice("alpha", january, feb_start),
            tenancy.issue_postpaid_invoice("alpha", january, march_start),
        );
        let jan_invoice = issued.unwrap();
        assert_eq!(jan_invoice, replay.unwrap());
        assert_eq!(
            jan_invoice.totals,
            PostpaidTotals {
                subtotal_minor: 2,
                tax_minor: 1,
                total_minor: 3
            }
        );
        assert_eq!(
            jan_invoice.items,
            vec![PostpaidInvoiceItem {
                cdr_id: jan_call,
                ended_ms: jan_end,
                net_micros: 15_000
            }]
        );
        let credit = tenancy.postpaid_credit("alpha").await.unwrap().unwrap();
        assert_eq!(
            (
                credit.unbilled_minor,
                credit.unpaid_minor,
                credit.exposure_minor().unwrap()
            ),
            (3, 3, 6)
        );

        tenancy
            .reserve_postpaid("alpha", "USD", late_jan, 15_000)
            .await
            .unwrap();
        closed_cdr(&tenancy, "alpha", late_jan, jan_end - 1).await;
        tenancy
            .settle_postpaid("alpha", late_jan, 15_000)
            .await
            .unwrap();
        assert_eq!(
            tenancy
                .issue_postpaid_invoice("alpha", january, march_start)
                .await
                .unwrap(),
            jan_invoice
        );
        let feb_invoice = tenancy
            .issue_postpaid_invoice("alpha", february, march_start)
            .await
            .unwrap();
        assert_eq!(feb_invoice.totals.total_minor, 4);
        assert_eq!(
            feb_invoice
                .items
                .iter()
                .map(|item| item.cdr_id)
                .collect::<Vec<_>>(),
            [late_jan, feb_call]
        );
        assert_eq!(
            tenancy
                .postpaid_credit("alpha")
                .await
                .unwrap()
                .unwrap()
                .exposure_minor()
                .unwrap(),
            7
        );

        let payment = Uuid::new_v4();
        assert!(matches!(
            tenancy
                .record_postpaid_payment("beta", jan_invoice.id, payment, 3)
                .await,
            Err(PostpaidError::NotFound)
        ));
        assert!(matches!(
            tenancy
                .record_postpaid_payment("alpha", jan_invoice.id, payment, 2)
                .await,
            Err(PostpaidError::Conflict)
        ));
        let (paid, replay) = tokio::join!(
            tenancy.record_postpaid_payment("alpha", jan_invoice.id, payment, 3),
            tenancy.record_postpaid_payment("alpha", jan_invoice.id, payment, 3),
        );
        paid.unwrap();
        replay.unwrap();
        assert!(matches!(
            tenancy
                .record_postpaid_payment("alpha", feb_invoice.id, payment, 4)
                .await,
            Err(PostpaidError::Conflict)
        ));
        assert!(matches!(
            tenancy
                .record_postpaid_payment("alpha", jan_invoice.id, Uuid::new_v4(), 3)
                .await,
            Err(PostpaidError::Conflict)
        ));
        tenancy.db.close().await;
        drop(tenancy);

        let tenancy = Tenancy::open(&config).await.unwrap();
        assert_eq!(
            tenancy
                .postpaid_credit("alpha")
                .await
                .unwrap()
                .unwrap()
                .exposure_minor()
                .unwrap(),
            4
        );
        assert_eq!(
            tenancy
                .issue_postpaid_invoice("alpha", january, march_start)
                .await
                .unwrap(),
            jan_invoice
        );
        tenancy.db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn postpaid_holds_tax_inclusive_credit_atomically_and_keeps_unbilled_usage_in_exposure() {
        let dir = std::env::temp_dir().join(format!("rusterisk-postpaid-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let config = TenancyConfig {
            state_path: dir.join("tenants.sqlite"),
            platform_subjects: vec!["test-operator".into()],
        };
        let tenancy = Tenancy::open(&config).await.unwrap();
        sqlx::query(
            "INSERT INTO console_tenants (id, name) VALUES ('alpha', 'Alpha'), ('beta', 'Beta')",
        )
        .execute(&tenancy.db)
        .await
        .unwrap();
        let policy = PostpaidPolicy::new(2, 1000).unwrap();
        assert!(matches!(
            tenancy
                .configure_postpaid("unknown", "USD", policy, 100)
                .await,
            Err(PostpaidError::NotFound)
        ));
        for tenant in ["alpha", "beta"] {
            tenancy
                .configure_postpaid(tenant, "USD", policy, 100)
                .await
                .unwrap();
        }
        assert!(matches!(
            tenancy
                .reserve_postpaid("alpha", "USD", Uuid::new_v4(), 1_000_000)
                .await,
            Err(PostpaidError::CreditLimit)
        ));
        let (left, right) = (Uuid::new_v4(), Uuid::new_v4());
        let (first, second) = tokio::join!(
            tenancy.reserve_postpaid("alpha", "USD", left, 600_000),
            tenancy.reserve_postpaid("alpha", "USD", right, 600_000),
        );
        let winning = match (first, second) {
            (Ok(()), Err(PostpaidError::CreditLimit)) => left,
            (Err(PostpaidError::CreditLimit), Ok(())) => right,
            other => panic!("expected exactly one hold: {other:?}"),
        };
        tenancy
            .reserve_postpaid("alpha", "USD", winning, 600_000)
            .await
            .unwrap();
        assert!(matches!(
            tenancy
                .reserve_postpaid("alpha", "EUR", winning, 600_000)
                .await,
            Err(PostpaidError::Conflict)
        ));
        assert!(matches!(
            tenancy.configure_postpaid("alpha", "USD", policy, 65).await,
            Err(PostpaidError::CreditLimit)
        ));
        tenancy
            .reserve_postpaid("beta", "USD", winning, 600_000)
            .await
            .unwrap();
        tenancy.settle_postpaid("beta", winning, 0).await.unwrap();
        assert_eq!(
            tenancy
                .postpaid_credit("alpha")
                .await
                .unwrap()
                .unwrap()
                .exposure_minor()
                .unwrap(),
            66
        );
        assert!(matches!(
            tenancy.settle_postpaid("alpha", winning, 600_001).await,
            Err(PostpaidError::ExceedsReservation)
        ));
        assert!(matches!(
            tenancy.settle_postpaid("alpha", winning, 400_000).await,
            Err(PostpaidError::CdrNotClosed)
        ));
        closed_cdr(&tenancy, "alpha", winning, 1_900_000_000_000).await;
        let (first, replay) = tokio::join!(
            tenancy.settle_postpaid("alpha", winning, 400_000),
            tenancy.settle_postpaid("alpha", winning, 400_000)
        );
        first.unwrap();
        replay.unwrap();
        assert!(matches!(
            tenancy.settle_postpaid("alpha", winning, 400_001).await,
            Err(PostpaidError::Conflict)
        ));
        let credit = tenancy.postpaid_credit("alpha").await.unwrap().unwrap();
        assert_eq!(
            (
                credit.reserved_minor,
                credit.unbilled_micros,
                credit.exposure_minor().unwrap()
            ),
            (0, 400_000, 44)
        );
        assert!(matches!(
            tenancy
                .reserve_postpaid("alpha", "USD", Uuid::new_v4(), 600_000)
                .await,
            Err(PostpaidError::CreditLimit)
        ));
        tenancy.db.close().await;
        drop(tenancy);
        let tenancy = Tenancy::open(&config).await.unwrap();
        assert_eq!(
            tenancy.postpaid_credit("alpha").await.unwrap(),
            Some(credit)
        );
        assert_eq!(
            tenancy
                .postpaid_credit("beta")
                .await
                .unwrap()
                .unwrap()
                .exposure_minor()
                .unwrap(),
            0
        );
        tenancy.db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
