use std::time::Duration;

use chrono::{DateTime, Utc};
use pbx_acd::rate_deck::{Rate, RateDeck};
use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use super::{rates::MAX_RATES, Tenancy};

#[derive(Debug, thiserror::Error)]
pub enum PrepaidError {
    #[error("invalid prepaid currency, amount, or reference")]
    Invalid,
    #[error("prepaid balance or reservation not found")]
    NotFound,
    #[error("prepaid currency does not match the tenant account")]
    CurrencyMismatch,
    #[error("insufficient available prepaid balance")]
    Insufficient,
    #[error("prepaid reference was already used with different terms or is closed")]
    Conflict,
    #[error("prepaid charge exceeds the reservation")]
    ExceedsReservation,
    #[error("no active retail rate for this call")]
    NoRetailRate,
    #[error("invalid retail rate deck")]
    RetailDeck,
    #[error("prepaid store unavailable: {0}")]
    Database(#[from] sqlx::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepaidBalance {
    pub currency: String,
    pub balance_micros: i64,
    pub reserved_micros: i64,
}

impl PrepaidBalance {
    pub fn available_micros(&self) -> i64 {
        self.balance_micros - self.reserved_micros
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepaidQuote {
    pub currency: String,
    pub prefix: String,
    pub micros_per_minute: u64,
    pub reserved_micros: i64,
    pub authorized_ms: u64,
}

pub fn prepaid_charge_micros(micros_per_minute: u64, elapsed: Duration) -> Option<i64> {
    let scaled = u128::from(micros_per_minute).checked_mul(elapsed.as_nanos())?;
    i64::try_from(scaled.div_ceil(Duration::from_secs(60).as_nanos())).ok()
}

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_accounts (
            tenant_id TEXT PRIMARY KEY NOT NULL REFERENCES console_tenants(id),
            currency TEXT NOT NULL, balance_micros INTEGER NOT NULL DEFAULT 0,
            reserved_micros INTEGER NOT NULL DEFAULT 0,
            CHECK (reserved_micros >= 0 AND balance_micros >= reserved_micros))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_credits (
            tenant_id TEXT NOT NULL REFERENCES console_prepaid_accounts(tenant_id),
            reference TEXT NOT NULL, amount_micros INTEGER NOT NULL CHECK (amount_micros > 0),
            PRIMARY KEY (tenant_id, reference))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_reservations (
            tenant_id TEXT NOT NULL REFERENCES console_prepaid_accounts(tenant_id),
            reference TEXT NOT NULL, reserved_micros INTEGER NOT NULL CHECK (reserved_micros > 0),
            charged_micros INTEGER CHECK (charged_micros BETWEEN 0 AND reserved_micros),
            PRIMARY KEY (tenant_id, reference))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_retail_decks (
            tenant_id TEXT PRIMARY KEY NOT NULL REFERENCES console_prepaid_accounts(tenant_id),
            deck_json TEXT NOT NULL)",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_quotes (
            tenant_id TEXT NOT NULL, reference TEXT NOT NULL,
            number TEXT NOT NULL, initial_ms INTEGER NOT NULL CHECK (initial_ms > 0),
            prefix TEXT NOT NULL, micros_per_minute INTEGER NOT NULL CHECK (micros_per_minute > 0),
            PRIMARY KEY (tenant_id, reference),
            FOREIGN KEY (tenant_id, reference) REFERENCES console_prepaid_reservations(tenant_id, reference))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_prepaid_usage (
            tenant_id TEXT NOT NULL, reference TEXT NOT NULL,
            authorized_ms INTEGER NOT NULL CHECK (authorized_ms > 0),
            checkpoint_ms INTEGER NOT NULL CHECK (checkpoint_ms BETWEEN 0 AND authorized_ms),
            PRIMARY KEY (tenant_id, reference),
            FOREIGN KEY (tenant_id, reference) REFERENCES console_prepaid_quotes(tenant_id, reference))",
    )
    .execute(db)
    .await?;
    Ok(())
}

fn validate(currency: &str, reference: Uuid, micros: i64) -> Result<(), PrepaidError> {
    if currency.len() != 3
        || !currency.bytes().all(|byte| byte.is_ascii_uppercase())
        || reference.is_nil()
        || micros <= 0
    {
        return Err(PrepaidError::Invalid);
    }
    Ok(())
}

pub(super) async fn balance<'e>(
    db: impl sqlx::SqliteExecutor<'e>,
    tenant: &str,
) -> Result<Option<PrepaidBalance>, sqlx::Error> {
    let row = sqlx::query_as::<_, (String, i64, i64)>(
        "SELECT currency, balance_micros, reserved_micros FROM console_prepaid_accounts WHERE tenant_id = ?",
    )
    .bind(tenant)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(currency, balance_micros, reserved_micros)| PrepaidBalance {
            currency,
            balance_micros,
            reserved_micros,
        },
    ))
}

async fn account(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    currency: &str,
) -> Result<PrepaidBalance, PrepaidError> {
    let account = balance(&mut **tx, tenant)
        .await?
        .ok_or(PrepaidError::NotFound)?;
    if account.currency != currency {
        return Err(PrepaidError::CurrencyMismatch);
    }
    Ok(account)
}

async fn reservation(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
) -> Result<Option<(i64, Option<i64>)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT reserved_micros, charged_micros FROM console_prepaid_reservations WHERE tenant_id = ? AND reference = ?",
    )
    .bind(tenant)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await
}

async fn reserve_funds(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    amount: i64,
    account: &PrepaidBalance,
) -> Result<(), PrepaidError> {
    if amount > account.available_micros() {
        return Err(PrepaidError::Insufficient);
    }
    sqlx::query("INSERT INTO console_prepaid_reservations (tenant_id, reference, reserved_micros) VALUES (?, ?, ?)")
        .bind(tenant).bind(reference).bind(amount).execute(&mut **tx).await?;
    sqlx::query("UPDATE console_prepaid_accounts SET reserved_micros = reserved_micros + ? WHERE tenant_id = ?")
        .bind(amount).bind(tenant).execute(&mut **tx).await?;
    Ok(())
}

async fn settle_funds(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    amount: i64,
) -> Result<(), PrepaidError> {
    let (reserved, charged) = reservation(tx, tenant, reference)
        .await?
        .ok_or(PrepaidError::NotFound)?;
    if let Some(charged) = charged {
        return if charged == amount {
            Ok(())
        } else {
            Err(PrepaidError::Conflict)
        };
    }
    if amount > reserved {
        return Err(PrepaidError::ExceedsReservation);
    }
    sqlx::query("UPDATE console_prepaid_reservations SET charged_micros = ? WHERE tenant_id = ? AND reference = ?")
        .bind(amount).bind(tenant).bind(reference).execute(&mut **tx).await?;
    sqlx::query("UPDATE console_prepaid_accounts SET balance_micros = balance_micros - ?, reserved_micros = reserved_micros - ? WHERE tenant_id = ?")
        .bind(amount).bind(reserved).bind(tenant).execute(&mut **tx).await?;
    Ok(())
}

struct PinnedQuote {
    number: String,
    initial_ms: i64,
    quote: PrepaidQuote,
    checkpoint_ms: u64,
    settled: bool,
}

async fn pinned_quote(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
) -> Result<Option<PinnedQuote>, PrepaidError> {
    let row: Option<(String, i64, String, i64, String, i64, Option<i64>, i64, i64)> = sqlx::query_as(
        "SELECT q.number, q.initial_ms, q.prefix, q.micros_per_minute, a.currency,
                r.reserved_micros, r.charged_micros, COALESCE(u.authorized_ms, q.initial_ms), COALESCE(u.checkpoint_ms, 0)
         FROM console_prepaid_quotes q
         JOIN console_prepaid_reservations r ON r.tenant_id = q.tenant_id AND r.reference = q.reference
         JOIN console_prepaid_accounts a ON a.tenant_id = q.tenant_id
         LEFT JOIN console_prepaid_usage u ON u.tenant_id = q.tenant_id AND u.reference = q.reference
         WHERE q.tenant_id = ? AND q.reference = ?",
    )
    .bind(tenant)
    .bind(reference)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((
        number,
        initial_ms,
        prefix,
        rate,
        currency,
        reserved_micros,
        charged,
        authorized_ms,
        checkpoint_ms,
    )) = row
    else {
        return Ok(None);
    };
    let micros_per_minute = u64::try_from(rate)
        .ok()
        .filter(|price| *price > 0)
        .ok_or(PrepaidError::RetailDeck)?;
    let authorized_ms = u64::try_from(authorized_ms).map_err(|_| PrepaidError::Invalid)?;
    let checkpoint_ms = u64::try_from(checkpoint_ms).map_err(|_| PrepaidError::Invalid)?;
    Ok(Some(PinnedQuote {
        number,
        initial_ms,
        quote: PrepaidQuote {
            currency,
            prefix,
            micros_per_minute,
            reserved_micros,
            authorized_ms,
        },
        checkpoint_ms,
        settled: charged.is_some(),
    }))
}

impl Tenancy {
    pub async fn prepaid_balance(
        &self,
        tenant: &str,
    ) -> Result<Option<PrepaidBalance>, PrepaidError> {
        Ok(balance(&self.db, tenant).await?)
    }

    /// Applies lab credit using a trusted operator-generated reference. Not exposed over HTTP.
    pub async fn credit_prepaid(
        &self,
        tenant: &str,
        currency: &str,
        reference: Uuid,
        micros: i64,
    ) -> Result<(), PrepaidError> {
        validate(currency, reference, micros)?;
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query(
            "INSERT INTO console_prepaid_accounts (tenant_id, currency)
             SELECT id, ? FROM console_tenants WHERE id = ? ON CONFLICT (tenant_id) DO NOTHING",
        )
        .bind(currency)
        .bind(tenant)
        .execute(&mut *tx)
        .await?;
        let account = account(&mut tx, tenant, currency).await?;
        let prior: Option<i64> = sqlx::query_scalar(
            "SELECT amount_micros FROM console_prepaid_credits WHERE tenant_id = ? AND reference = ?",
        )
        .bind(tenant)
        .bind(&reference)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(prior) = prior {
            return if prior == micros {
                Ok(())
            } else {
                Err(PrepaidError::Conflict)
            };
        }
        let total = account
            .balance_micros
            .checked_add(micros)
            .ok_or(PrepaidError::Invalid)?;
        sqlx::query("INSERT INTO console_prepaid_credits (tenant_id, reference, amount_micros) VALUES (?, ?, ?)")
            .bind(tenant).bind(reference).bind(micros).execute(&mut *tx).await?;
        sqlx::query("UPDATE console_prepaid_accounts SET balance_micros = ? WHERE tenant_id = ?")
            .bind(total)
            .bind(tenant)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Replaces the lab retail deck without affecting any already reserved call.
    pub async fn replace_prepaid_retail_deck(
        &self,
        tenant: &str,
        rates: Vec<Rate>,
    ) -> Result<(), PrepaidError> {
        if rates.len() > MAX_RATES
            || rates.iter().any(|rate| {
                rate.micros_per_minute == 0 || i64::try_from(rate.micros_per_minute).is_err()
            })
            || RateDeck::new(rates.iter().cloned()).is_err()
        {
            return Err(PrepaidError::RetailDeck);
        }
        let account = balance(&self.db, tenant)
            .await?
            .ok_or(PrepaidError::NotFound)?;
        if rates
            .iter()
            .any(|rate| !rate.currency.eq_ignore_ascii_case(&account.currency))
        {
            return Err(PrepaidError::CurrencyMismatch);
        }
        let json = serde_json::to_string(&rates).map_err(|_| PrepaidError::RetailDeck)?;
        sqlx::query(
            "INSERT INTO console_prepaid_retail_decks (tenant_id, deck_json) VALUES (?, ?)
             ON CONFLICT (tenant_id) DO UPDATE SET deck_json = excluded.deck_json",
        )
        .bind(tenant)
        .bind(json)
        .execute(&self.db)
        .await?;
        Ok(())
    }

    /// Prices the original destination and reserves the first window in the same transaction.
    pub async fn reserve_prepaid_call(
        &self,
        tenant: &str,
        reference: Uuid,
        number: &str,
        at: DateTime<Utc>,
        initial_ms: u32,
    ) -> Result<PrepaidQuote, PrepaidError> {
        let number = number.strip_prefix('+').unwrap_or(number);
        if reference.is_nil()
            || initial_ms == 0
            || !(1..=15).contains(&number.len())
            || !number.bytes().all(|byte| byte.is_ascii_digit())
        {
            return Err(PrepaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(pinned) = pinned_quote(&mut tx, tenant, &reference).await? {
            return if !pinned.settled
                && pinned.number == number
                && pinned.initial_ms == i64::from(initial_ms)
            {
                Ok(pinned.quote)
            } else {
                Err(PrepaidError::Conflict)
            };
        }
        if reservation(&mut tx, tenant, &reference).await?.is_some() {
            return Err(PrepaidError::Conflict);
        }
        let account = balance(&mut *tx, tenant)
            .await?
            .ok_or(PrepaidError::NotFound)?;
        let json: String = sqlx::query_scalar(
            "SELECT deck_json FROM console_prepaid_retail_decks WHERE tenant_id = ?",
        )
        .bind(tenant)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(PrepaidError::NoRetailRate)?;
        let rates: Vec<Rate> = serde_json::from_str(&json).map_err(|_| PrepaidError::RetailDeck)?;
        let deck = RateDeck::new(rates).map_err(|_| PrepaidError::RetailDeck)?;
        let rate = deck
            .lookup(number, &account.currency, at)
            .map_err(|_| PrepaidError::Invalid)?
            .ok_or(PrepaidError::NoRetailRate)?;
        let price = i64::try_from(rate.micros_per_minute)
            .ok()
            .filter(|price| *price > 0)
            .ok_or(PrepaidError::RetailDeck)?;
        let reserved_micros = prepaid_charge_micros(
            rate.micros_per_minute,
            Duration::from_millis(u64::from(initial_ms)),
        )
        .ok_or(PrepaidError::Invalid)?;
        reserve_funds(&mut tx, tenant, &reference, reserved_micros, &account).await?;
        sqlx::query("INSERT INTO console_prepaid_quotes (tenant_id, reference, number, initial_ms, prefix, micros_per_minute) VALUES (?, ?, ?, ?, ?, ?)")
            .bind(tenant).bind(reference).bind(number).bind(i64::from(initial_ms)).bind(&rate.prefix).bind(price)
            .execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(PrepaidQuote {
            currency: account.currency,
            prefix: rate.prefix.clone(),
            micros_per_minute: rate.micros_per_minute,
            reserved_micros,
            authorized_ms: u64::from(initial_ms),
        })
    }

    /// Records observed answered time and extends the cumulative deadline only as far as funds allow.
    pub async fn advance_prepaid_call(
        &self,
        tenant: &str,
        reference: Uuid,
        confirmed_ms: u64,
        target_ms: u64,
    ) -> Result<PrepaidQuote, PrepaidError> {
        if reference.is_nil() || target_ms < confirmed_ms || i64::try_from(target_ms).is_err() {
            return Err(PrepaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let pinned = pinned_quote(&mut tx, tenant, &reference)
            .await?
            .ok_or(PrepaidError::NotFound)?;
        if pinned.settled {
            return Err(PrepaidError::Conflict);
        }
        let mut quote = pinned.quote;
        if confirmed_ms > quote.authorized_ms {
            return Err(PrepaidError::ExceedsReservation);
        }
        let checkpoint = confirmed_ms.max(pinned.checkpoint_ms);
        let previous_deadline = quote.authorized_ms;
        if target_ms > previous_deadline {
            let balance = balance(&mut *tx, tenant)
                .await?
                .ok_or(PrepaidError::NotFound)?;
            let available = balance
                .available_micros()
                .checked_add(quote.reserved_micros)
                .ok_or(PrepaidError::Invalid)?;
            let budget = u128::try_from(available).map_err(|_| PrepaidError::Invalid)?;
            let affordable_ms = budget * 60_000 / u128::from(quote.micros_per_minute);
            let authorized_ms = u128::from(target_ms).min(affordable_ms) as u64;
            if authorized_ms > quote.authorized_ms {
                let reserved = prepaid_charge_micros(
                    quote.micros_per_minute,
                    Duration::from_millis(authorized_ms),
                )
                .ok_or(PrepaidError::Invalid)?;
                let delta = reserved - quote.reserved_micros;
                sqlx::query("UPDATE console_prepaid_accounts SET reserved_micros = reserved_micros + ? WHERE tenant_id = ?")
                    .bind(delta).bind(tenant).execute(&mut *tx).await?;
                sqlx::query("UPDATE console_prepaid_reservations SET reserved_micros = ? WHERE tenant_id = ? AND reference = ?")
                    .bind(reserved).bind(tenant).bind(&reference).execute(&mut *tx).await?;
                quote.reserved_micros = reserved;
                quote.authorized_ms = authorized_ms;
            }
        }
        if checkpoint != pinned.checkpoint_ms || quote.authorized_ms > previous_deadline {
            sqlx::query(
                "INSERT INTO console_prepaid_usage (tenant_id, reference, authorized_ms, checkpoint_ms) VALUES (?, ?, ?, ?)
                 ON CONFLICT (tenant_id, reference) DO UPDATE SET authorized_ms = excluded.authorized_ms, checkpoint_ms = excluded.checkpoint_ms",
            )
            .bind(tenant).bind(reference).bind(quote.authorized_ms as i64).bind(checkpoint as i64).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(quote)
    }

    /// Settles using the pinned rate, never the currently configured deck.
    pub async fn settle_prepaid_call(
        &self,
        tenant: &str,
        reference: Uuid,
        elapsed: Duration,
    ) -> Result<i64, PrepaidError> {
        if reference.is_nil() {
            return Err(PrepaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let pinned = pinned_quote(&mut tx, tenant, &reference)
            .await?
            .ok_or(PrepaidError::NotFound)?;
        if elapsed > Duration::from_millis(pinned.quote.authorized_ms) {
            return Err(PrepaidError::ExceedsReservation);
        }
        if elapsed < Duration::from_millis(pinned.checkpoint_ms) {
            return Err(PrepaidError::Conflict);
        }
        let charge = prepaid_charge_micros(pinned.quote.micros_per_minute, elapsed)
            .ok_or(PrepaidError::Invalid)?;
        settle_funds(&mut tx, tenant, &reference, charge).await?;
        if !pinned.settled {
            super::margin::save_billed_duration(&mut tx, tenant, &reference, elapsed, false)
                .await?;
        }
        tx.commit().await?;
        Ok(charge)
    }

    /// Requires the exclusive SIP writer lock and must run before starting the tenant listener.
    pub async fn recover_prepaid_calls(&self, tenant: &str) -> Result<usize, PrepaidError> {
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let open: Vec<(String, i64, i64)> = sqlx::query_as(
            "SELECT q.reference, q.micros_per_minute, COALESCE(u.checkpoint_ms, 0)
             FROM console_prepaid_quotes q
             JOIN console_prepaid_reservations r ON r.tenant_id = q.tenant_id AND r.reference = q.reference
             LEFT JOIN console_prepaid_usage u ON u.tenant_id = q.tenant_id AND u.reference = q.reference
             WHERE q.tenant_id = ? AND r.charged_micros IS NULL",
        )
        .bind(tenant).fetch_all(&mut *tx).await?;
        for (reference, rate, checkpoint) in &open {
            let rate = u64::try_from(*rate).map_err(|_| PrepaidError::RetailDeck)?;
            let elapsed = Duration::from_millis(
                u64::try_from(*checkpoint).map_err(|_| PrepaidError::Invalid)?,
            );
            let charge = prepaid_charge_micros(rate, elapsed).ok_or(PrepaidError::Invalid)?;
            settle_funds(&mut tx, tenant, reference, charge).await?;
            super::margin::save_billed_duration(&mut tx, tenant, reference, elapsed, true).await?;
        }
        tx.commit().await?;
        Ok(open.len())
    }

    #[cfg(test)]
    async fn reserve_prepaid(
        &self,
        tenant: &str,
        currency: &str,
        reference: Uuid,
        micros: i64,
    ) -> Result<(), PrepaidError> {
        validate(currency, reference, micros)?;
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let account = account(&mut tx, tenant, currency).await?;
        if let Some(prior) = reservation(&mut tx, tenant, &reference).await? {
            return if prior == (micros, None) {
                Ok(())
            } else {
                Err(PrepaidError::Conflict)
            };
        }
        reserve_funds(&mut tx, tenant, &reference, micros, &account).await?;
        tx.commit().await?;
        Ok(())
    }

    #[cfg(test)]
    async fn settle_prepaid(
        &self,
        tenant: &str,
        reference: Uuid,
        micros: i64,
    ) -> Result<(), PrepaidError> {
        if reference.is_nil() || micros < 0 {
            return Err(PrepaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        settle_funds(&mut tx, tenant, &reference, micros).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TenancyConfig;

    #[test]
    fn prepaid_rounds_cumulative_cost_once_and_rejects_overflow() {
        assert_eq!(prepaid_charge_micros(7, Duration::ZERO), Some(0));
        assert_eq!(prepaid_charge_micros(7, Duration::from_secs(15)), Some(2));
        assert_eq!(prepaid_charge_micros(7, Duration::from_secs(45)), Some(6));
        assert_eq!(prepaid_charge_micros(7, Duration::from_secs(60)), Some(7));
        assert_eq!(
            prepaid_charge_micros(u64::MAX, Duration::from_secs(60)),
            None
        );
        assert_eq!(prepaid_charge_micros(u64::MAX, Duration::MAX), None);
    }

    #[tokio::test]
    async fn prepaid_reservation_pins_the_tenants_active_retail_rate() {
        let dir = std::env::temp_dir().join(format!("rusterisk-retail-{}", Uuid::new_v4()));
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
        let at = DateTime::from_timestamp(100, 0).unwrap();
        let rate = |prefix: &str, price, start| Rate {
            prefix: prefix.into(),
            currency: "USD".into(),
            micros_per_minute: price,
            effective_from: DateTime::from_timestamp(start, 0).unwrap(),
            effective_until: None,
        };
        for tenant in ["alpha", "beta"] {
            tenancy
                .credit_prepaid(tenant, "USD", Uuid::new_v4(), 2000)
                .await
                .unwrap();
        }
        let wholesale = serde_json::json!({"rates": [rate("6221", 1, 0)]}).to_string();
        sqlx::query("INSERT INTO console_tenant_rate_decks (tenant_id, carrier_id, deck_json) VALUES ('alpha', 'carrier', ?)")
            .bind(wholesale).execute(&tenancy.db).await.unwrap();
        let reference = Uuid::new_v4();
        assert!(matches!(
            tenancy
                .reserve_prepaid_call("alpha", reference, "+6221234", at, 30_000)
                .await,
            Err(PrepaidError::NoRetailRate)
        ));
        tenancy
            .replace_prepaid_retail_deck(
                "alpha",
                vec![
                    rate("62", 900, 0),
                    rate("6221", 1200, 0),
                    rate("6221", 1800, 200),
                ],
            )
            .await
            .unwrap();
        assert!(matches!(
            tenancy
                .replace_prepaid_retail_deck("alpha", vec![rate("6221", 0, 0)])
                .await,
            Err(PrepaidError::RetailDeck)
        ));
        let quote = tenancy
            .reserve_prepaid_call("alpha", reference, "+6221234", at, 30_000)
            .await
            .unwrap();
        assert_eq!(
            quote,
            PrepaidQuote {
                currency: "USD".into(),
                prefix: "6221".into(),
                micros_per_minute: 1200,
                reserved_micros: 600,
                authorized_ms: 30_000,
            }
        );
        assert!(matches!(
            tenancy
                .reserve_prepaid_call("beta", reference, "6221234", at, 30_000)
                .await,
            Err(PrepaidError::NoRetailRate)
        ));
        assert!(matches!(
            tenancy
                .settle_prepaid_call("beta", reference, Duration::ZERO)
                .await,
            Err(PrepaidError::NotFound)
        ));
        tenancy
            .replace_prepaid_retail_deck("alpha", vec![rate("6221", 2400, 0)])
            .await
            .unwrap();
        let newer = DateTime::from_timestamp(300, 0).unwrap();
        assert_eq!(
            tenancy
                .reserve_prepaid_call("alpha", reference, "6221234", newer, 30_000)
                .await
                .unwrap(),
            quote
        );
        assert!(matches!(
            tenancy
                .reserve_prepaid_call("alpha", reference, "6221235", newer, 30_000)
                .await,
            Err(PrepaidError::Conflict)
        ));
        assert!(matches!(
            tenancy
                .reserve_prepaid_call("alpha", reference, "6221234", newer, 15_000)
                .await,
            Err(PrepaidError::Conflict)
        ));
        let (left, right) = (Uuid::new_v4(), Uuid::new_v4());
        let (a, b) = tokio::join!(
            tenancy.reserve_prepaid_call("alpha", left, "6221234", newer, 30_000),
            tenancy.reserve_prepaid_call("alpha", right, "6221234", newer, 30_000),
        );
        let updated = match (a, b) {
            (Ok(updated), Err(PrepaidError::Insufficient))
            | (Err(PrepaidError::Insufficient), Ok(updated)) => updated,
            other => panic!("expected one new quote and one denial: {other:?}"),
        };
        assert_eq!(
            (updated.micros_per_minute, updated.reserved_micros),
            (2400, 1200)
        );
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            200
        );
        tenancy.db.close().await;
        drop(tenancy);

        let tenancy = Tenancy::open(&config).await.unwrap();
        assert!(matches!(
            tenancy
                .settle_prepaid_call("alpha", reference, Duration::from_secs(31))
                .await,
            Err(PrepaidError::ExceedsReservation)
        ));
        for _ in 0..2 {
            assert_eq!(
                tenancy
                    .settle_prepaid_call("alpha", reference, Duration::from_millis(12_500))
                    .await
                    .unwrap(),
                250
            );
        }
        assert!(matches!(
            tenancy
                .reserve_prepaid_call("alpha", reference, "6221234", newer, 30_000)
                .await,
            Err(PrepaidError::Conflict)
        ));
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            550
        );
        tenancy.db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn prepaid_deadline_uses_only_available_credit_and_recovers_only_confirmed_usage() {
        let dir = std::env::temp_dir().join(format!("rusterisk-checkpoint-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let config = TenancyConfig {
            state_path: dir.join("tenants.sqlite"),
            platform_subjects: vec!["test-operator".into()],
        };
        let tenancy = Tenancy::open(&config).await.unwrap();
        let writer = tenancy.lock_sip_writer().unwrap();
        sqlx::query(
            "INSERT INTO console_tenants (id, name) VALUES ('alpha', 'Alpha'), ('beta', 'Beta')",
        )
        .execute(&tenancy.db)
        .await
        .unwrap();
        let at = DateTime::from_timestamp(100, 0).unwrap();
        let (active, unanswered, other_tenant) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        for tenant in ["alpha", "beta"] {
            tenancy
                .credit_prepaid(tenant, "USD", Uuid::new_v4(), 100)
                .await
                .unwrap();
            tenancy
                .replace_prepaid_retail_deck(
                    tenant,
                    vec![Rate {
                        prefix: "1".into(),
                        currency: "USD".into(),
                        micros_per_minute: 60_000,
                        effective_from: DateTime::from_timestamp(0, 0).unwrap(),
                        effective_until: None,
                    }],
                )
                .await
                .unwrap();
        }
        assert_eq!(
            tenancy
                .reserve_prepaid_call("alpha", active, "1234", at, 40)
                .await
                .unwrap()
                .authorized_ms,
            40
        );
        tenancy
            .reserve_prepaid_call("alpha", unanswered, "1234", at, 20)
            .await
            .unwrap();
        tenancy
            .reserve_prepaid_call("beta", other_tenant, "1234", at, 20)
            .await
            .unwrap();
        let extended = tenancy
            .advance_prepaid_call("alpha", active, 32, 150)
            .await
            .unwrap();
        assert_eq!((extended.authorized_ms, extended.reserved_micros), (80, 80));
        assert_eq!(
            tenancy
                .advance_prepaid_call("alpha", active, 77, 150)
                .await
                .unwrap(),
            extended
        );
        assert_eq!(
            tenancy
                .advance_prepaid_call("alpha", active, 10, 50)
                .await
                .unwrap(),
            extended
        );
        assert!(matches!(
            tenancy.advance_prepaid_call("alpha", active, 81, 150).await,
            Err(PrepaidError::ExceedsReservation)
        ));
        assert!(matches!(
            tenancy
                .settle_prepaid_call("alpha", active, Duration::from_millis(76))
                .await,
            Err(PrepaidError::Conflict)
        ));
        tenancy.db.close().await;
        drop(tenancy);
        drop(writer);

        let tenancy = Tenancy::open(&config).await.unwrap();
        let writer = tenancy.lock_sip_writer().unwrap();
        assert_eq!(tenancy.recover_prepaid_calls("alpha").await.unwrap(), 2);
        assert_eq!(tenancy.recover_prepaid_calls("alpha").await.unwrap(), 0);
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            23
        );
        assert_eq!(
            tenancy
                .prepaid_balance("beta")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            80
        );
        assert_eq!(
            tenancy
                .settle_prepaid_call("alpha", active, Duration::from_millis(77))
                .await
                .unwrap(),
            77
        );
        assert_eq!(
            tenancy
                .settle_prepaid_call("alpha", unanswered, Duration::ZERO)
                .await
                .unwrap(),
            0
        );
        assert!(matches!(
            tenancy.advance_prepaid_call("alpha", active, 77, 100).await,
            Err(PrepaidError::Conflict)
        ));
        tenancy.db.close().await;
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn prepaid_transactions_isolate_tenants_prevent_double_spend_and_survive_reopen() {
        let dir = std::env::temp_dir().join(format!("rusterisk-prepaid-{}", Uuid::new_v4()));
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
        let credit = Uuid::new_v4();
        assert!(matches!(
            tenancy.credit_prepaid("unknown", "USD", credit, 100).await,
            Err(PrepaidError::NotFound)
        ));
        let (a, replay) = tokio::join!(
            tenancy.credit_prepaid("alpha", "USD", credit, 100),
            tenancy.credit_prepaid("alpha", "USD", credit, 100)
        );
        a.unwrap();
        replay.unwrap();
        assert!(matches!(
            tenancy.credit_prepaid("alpha", "USD", credit, 101).await,
            Err(PrepaidError::Conflict)
        ));
        assert!(matches!(
            tenancy
                .credit_prepaid("alpha", "USD", Uuid::new_v4(), i64::MAX)
                .await,
            Err(PrepaidError::Invalid)
        ));
        tenancy
            .credit_prepaid("beta", "EUR", credit, 80)
            .await
            .unwrap();

        let (left, right) = (Uuid::new_v4(), Uuid::new_v4());
        let (a, b) = tokio::join!(
            tenancy.reserve_prepaid("alpha", "USD", left, 70),
            tenancy.reserve_prepaid("alpha", "USD", right, 70)
        );
        let winning = match (a, b) {
            (Ok(()), Err(PrepaidError::Insufficient)) => left,
            (Err(PrepaidError::Insufficient), Ok(())) => right,
            other => panic!("expected only one reservation to succeed: {other:?}"),
        };
        tenancy
            .reserve_prepaid("alpha", "USD", winning, 70)
            .await
            .unwrap();
        assert!(matches!(
            tenancy.reserve_prepaid("alpha", "EUR", winning, 70).await,
            Err(PrepaidError::CurrencyMismatch)
        ));
        assert!(matches!(
            tenancy.settle_prepaid("beta", winning, 20).await,
            Err(PrepaidError::NotFound)
        ));
        assert!(matches!(
            tenancy.settle_prepaid("alpha", winning, 71).await,
            Err(PrepaidError::ExceedsReservation)
        ));
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            30
        );
        tenancy.db.close().await;
        drop(tenancy);

        let tenancy = Tenancy::open(&config).await.unwrap();
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            30
        );
        let (a, replay) = tokio::join!(
            tenancy.settle_prepaid("alpha", winning, 20),
            tenancy.settle_prepaid("alpha", winning, 20)
        );
        a.unwrap();
        replay.unwrap();
        assert!(matches!(
            tenancy.settle_prepaid("alpha", winning, 21).await,
            Err(PrepaidError::Conflict)
        ));
        assert!(matches!(
            tenancy.reserve_prepaid("alpha", "USD", winning, 70).await,
            Err(PrepaidError::Conflict)
        ));
        assert_eq!(
            tenancy
                .prepaid_balance("alpha")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            80
        );
        tenancy
            .reserve_prepaid("beta", "EUR", winning, 80)
            .await
            .unwrap();
        tenancy.settle_prepaid("beta", winning, 0).await.unwrap();
        assert_eq!(
            tenancy
                .prepaid_balance("beta")
                .await
                .unwrap()
                .unwrap()
                .available_micros(),
            80
        );
        tenancy.db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
