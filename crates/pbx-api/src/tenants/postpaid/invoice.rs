use chrono::{DateTime, Datelike, Months, NaiveDate, Utc};
use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use super::{account, PostpaidError, PostpaidPolicy, PostpaidTotals, Tenancy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostpaidInvoiceItem {
    pub cdr_id: Uuid,
    pub ended_ms: i64,
    pub net_micros: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostpaidInvoice {
    pub id: Uuid,
    pub period_start: NaiveDate,
    pub issued_at: DateTime<Utc>,
    pub currency: String,
    pub policy: PostpaidPolicy,
    pub totals: PostpaidTotals,
    pub items: Vec<PostpaidInvoiceItem>,
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_periods (
            tenant_id TEXT NOT NULL REFERENCES console_postpaid_accounts(tenant_id), period_ms INTEGER NOT NULL,
            net_micros INTEGER NOT NULL CHECK (net_micros > 0), gross_minor INTEGER NOT NULL CHECK (gross_minor >= 0),
            PRIMARY KEY (tenant_id, period_ms))",
    ).execute(db).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_items (
            tenant_id TEXT NOT NULL, cdr_id TEXT NOT NULL, period_ms INTEGER NOT NULL,
            ended_ms INTEGER NOT NULL, net_micros INTEGER NOT NULL CHECK (net_micros > 0),
            PRIMARY KEY (tenant_id, cdr_id),
            FOREIGN KEY (tenant_id, cdr_id) REFERENCES console_tenant_cdrs(tenant_id, id),
            FOREIGN KEY (tenant_id, cdr_id) REFERENCES console_postpaid_reservations(tenant_id, reference),
            FOREIGN KEY (tenant_id, period_ms) REFERENCES console_postpaid_periods(tenant_id, period_ms))",
    ).execute(db).await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS console_postpaid_items_by_period ON console_postpaid_items (tenant_id, period_ms, ended_ms, cdr_id)")
        .execute(db).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_invoices (
            tenant_id TEXT NOT NULL, id TEXT NOT NULL, period_ms INTEGER NOT NULL,
            issued_ms INTEGER NOT NULL, currency TEXT NOT NULL, minor_digits INTEGER NOT NULL, tax_basis_points INTEGER NOT NULL,
            subtotal_minor INTEGER NOT NULL, tax_minor INTEGER NOT NULL, total_minor INTEGER NOT NULL,
            PRIMARY KEY (tenant_id, id), UNIQUE (tenant_id, period_ms),
            FOREIGN KEY (tenant_id, period_ms) REFERENCES console_postpaid_periods(tenant_id, period_ms))",
    ).execute(db).await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_payments (
            tenant_id TEXT NOT NULL, reference TEXT NOT NULL, invoice_id TEXT NOT NULL,
            PRIMARY KEY (tenant_id, reference), UNIQUE (tenant_id, invoice_id),
            FOREIGN KEY (tenant_id, invoice_id) REFERENCES console_postpaid_invoices(tenant_id, id))",
    ).execute(db).await?;
    Ok(())
}

fn utc_midnight(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(chrono::NaiveTime::MIN).and_utc()
}

fn next_month(day: NaiveDate) -> Result<NaiveDate, PostpaidError> {
    day.checked_add_months(Months::new(1))
        .ok_or(PostpaidError::Invalid)
}

async fn period_amount(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    period_ms: i64,
) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT net_micros FROM console_postpaid_periods WHERE tenant_id = ? AND period_ms = ?",
    )
    .bind(tenant)
    .bind(period_ms)
    .fetch_optional(&mut **tx)
    .await
}

pub(super) async fn record_usage(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    policy: PostpaidPolicy,
    net_micros: i64,
) -> Result<(), PostpaidError> {
    let ended_ms: i64 = sqlx::query_scalar(
        "SELECT ended_ms FROM console_tenant_cdrs WHERE tenant_id = ? AND id = ?
         AND answered_ms IS NOT NULL AND ended_ms > 0 AND ended_ms >= answered_ms",
    )
    .bind(tenant)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or(PostpaidError::CdrNotClosed)?;
    let day = DateTime::from_timestamp_millis(ended_ms)
        .ok_or(PostpaidError::Invalid)?
        .date_naive();
    let mut month = day.with_day(1).ok_or(PostpaidError::Invalid)?;
    let period_ms = loop {
        let period_ms = utc_midnight(month).timestamp_millis();
        let issued: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM console_postpaid_invoices WHERE tenant_id = ? AND period_ms = ?)")
            .bind(tenant).bind(period_ms).fetch_one(&mut **tx).await?;
        if !issued {
            break period_ms;
        }
        month = next_month(month)?;
    };
    let net_total = period_amount(tx, tenant, period_ms)
        .await?
        .unwrap_or_default()
        .checked_add(net_micros)
        .ok_or(PostpaidError::Invalid)?;
    let gross = policy.invoice_totals(net_total)?.total_minor;
    sqlx::query(
        "INSERT INTO console_postpaid_periods (tenant_id, period_ms, net_micros, gross_minor) VALUES (?, ?, ?, ?)
         ON CONFLICT (tenant_id, period_ms) DO UPDATE SET net_micros = excluded.net_micros, gross_minor = excluded.gross_minor",
    ).bind(tenant).bind(period_ms).bind(net_total).bind(gross).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO console_postpaid_items (tenant_id, cdr_id, period_ms, ended_ms, net_micros) VALUES (?, ?, ?, ?, ?)")
        .bind(tenant).bind(reference).bind(period_ms).bind(ended_ms).bind(net_micros).execute(&mut **tx).await?;
    Ok(())
}

async fn load_invoice(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    period_start: NaiveDate,
) -> Result<Option<PostpaidInvoice>, PostpaidError> {
    let period_ms = utc_midnight(period_start).timestamp_millis();
    let row: Option<(String, i64, String, u8, u16, i64, i64, i64)> = sqlx::query_as(
        "SELECT id, issued_ms, currency, minor_digits, tax_basis_points, subtotal_minor, tax_minor, total_minor
         FROM console_postpaid_invoices WHERE tenant_id = ? AND period_ms = ?",
    ).bind(tenant).bind(period_ms).fetch_optional(&mut **tx).await?;
    let Some((id, issued_ms, currency, digits, tax_bps, subtotal_minor, tax_minor, total_minor)) =
        row
    else {
        return Ok(None);
    };
    let rows: Vec<(String, i64, i64)> = sqlx::query_as(
        "SELECT cdr_id, ended_ms, net_micros FROM console_postpaid_items
         WHERE tenant_id = ? AND period_ms = ? ORDER BY ended_ms, cdr_id",
    )
    .bind(tenant)
    .bind(period_ms)
    .fetch_all(&mut **tx)
    .await?;
    let items = rows
        .into_iter()
        .map(|(cdr_id, ended_ms, net_micros)| {
            Ok(PostpaidInvoiceItem {
                cdr_id: Uuid::parse_str(&cdr_id).map_err(|_| PostpaidError::Invalid)?,
                ended_ms,
                net_micros,
            })
        })
        .collect::<Result<_, PostpaidError>>()?;
    Ok(Some(PostpaidInvoice {
        id: Uuid::parse_str(&id).map_err(|_| PostpaidError::Invalid)?,
        period_start,
        issued_at: DateTime::from_timestamp_millis(issued_ms).ok_or(PostpaidError::Invalid)?,
        currency,
        policy: PostpaidPolicy::new(digits, tax_bps)?,
        totals: PostpaidTotals {
            subtotal_minor,
            tax_minor,
            total_minor,
        },
        items,
    }))
}

impl Tenancy {
    /// Issues or retrieves the tenant's immutable lab invoice for a closed UTC calendar month.
    pub async fn issue_postpaid_invoice(
        &self,
        tenant: &str,
        period_start: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<PostpaidInvoice, PostpaidError> {
        if period_start.day() != 1 {
            return Err(PostpaidError::Invalid);
        }
        if now < utc_midnight(next_month(period_start)?) {
            return Err(PostpaidError::PeriodOpen);
        }
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(invoice) = load_invoice(&mut tx, tenant, period_start).await? {
            return Ok(invoice);
        }
        let period_ms = utc_midnight(period_start).timestamp_millis();
        let credit = account(&mut *tx, tenant)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        let period_net = period_amount(&mut tx, tenant, period_ms)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        let totals = credit.policy.invoice_totals(period_net)?;
        sqlx::query(
            "INSERT INTO console_postpaid_invoices (tenant_id, id, period_ms, issued_ms, currency, minor_digits,
                                                    tax_basis_points, subtotal_minor, tax_minor, total_minor)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        ).bind(tenant).bind(Uuid::now_v7().to_string()).bind(period_ms).bind(now.timestamp_millis()).bind(&credit.currency)
            .bind(i64::from(credit.policy.minor_digits)).bind(i64::from(credit.policy.tax_basis_points))
            .bind(totals.subtotal_minor).bind(totals.tax_minor).bind(totals.total_minor).execute(&mut *tx).await?;
        sqlx::query("UPDATE console_postpaid_accounts SET unpaid_minor = unpaid_minor + ? WHERE tenant_id = ?")
            .bind(totals.total_minor).bind(tenant).execute(&mut *tx).await?;
        let updated = account(&mut *tx, tenant)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        if updated.exposure_minor()? != credit.exposure_minor()? {
            return Err(PostpaidError::Conflict);
        }
        let invoice = load_invoice(&mut tx, tenant, period_start)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        tx.commit().await?;
        Ok(invoice)
    }

    /// Records a trusted operator's full lab settlement, with no external payment side effect.
    pub async fn record_postpaid_payment(
        &self,
        tenant: &str,
        invoice_id: Uuid,
        reference: Uuid,
        paid_minor: i64,
    ) -> Result<(), PostpaidError> {
        if invoice_id.is_nil() || reference.is_nil() || paid_minor < 0 {
            return Err(PostpaidError::Invalid);
        }
        let invoice = invoice_id.to_string();
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let total: i64 = sqlx::query_scalar(
            "SELECT total_minor FROM console_postpaid_invoices WHERE tenant_id = ? AND id = ?",
        )
        .bind(tenant)
        .bind(&invoice)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PostpaidError::NotFound)?;
        if paid_minor != total {
            return Err(PostpaidError::Conflict);
        }
        let prior: Option<(String, String)> = sqlx::query_as(
            "SELECT invoice_id, reference FROM console_postpaid_payments WHERE tenant_id = ? AND (invoice_id = ? OR reference = ?)",
        ).bind(tenant).bind(&invoice).bind(&reference).fetch_optional(&mut *tx).await?;
        if let Some(prior) = prior {
            return if prior == (invoice, reference) {
                Ok(())
            } else {
                Err(PostpaidError::Conflict)
            };
        }
        sqlx::query("INSERT INTO console_postpaid_payments (tenant_id, reference, invoice_id) VALUES (?, ?, ?)")
            .bind(tenant).bind(reference).bind(invoice).execute(&mut *tx).await?;
        sqlx::query("UPDATE console_postpaid_accounts SET unpaid_minor = unpaid_minor - ? WHERE tenant_id = ?")
            .bind(paid_minor).bind(tenant).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(())
    }
}
