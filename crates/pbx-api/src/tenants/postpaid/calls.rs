use std::time::Duration;

use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use super::{account, reserve_hold, PostpaidError, Tenancy};
use crate::prepaid_charge_micros;

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_postpaid_call_pricing (
            tenant_id TEXT NOT NULL, reference TEXT NOT NULL,
            rate_micros INTEGER NOT NULL CHECK (rate_micros > 0),
            authorized_ms INTEGER NOT NULL CHECK (authorized_ms > 0),
            checkpoint_ms INTEGER NOT NULL DEFAULT 0 CHECK (checkpoint_ms BETWEEN 0 AND authorized_ms),
            final_ms INTEGER CHECK (final_ms BETWEEN checkpoint_ms AND authorized_ms),
            PRIMARY KEY (tenant_id, reference),
            FOREIGN KEY (tenant_id, reference) REFERENCES console_postpaid_reservations(tenant_id, reference))",
    ).execute(db).await?;
    Ok(())
}

struct Pricing {
    rate_micros: u64,
    authorized_ms: u64,
    checkpoint_ms: u64,
    final_ms: Option<u64>,
    held_minor: i64,
}

async fn pricing(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
) -> Result<Pricing, PostpaidError> {
    let (rate, authorized, checkpoint, final_ms, held_minor): (i64, i64, i64, Option<i64>, i64) = sqlx::query_as(
        "SELECT p.rate_micros, p.authorized_ms, p.checkpoint_ms, p.final_ms, r.held_minor
         FROM console_postpaid_call_pricing p JOIN console_postpaid_reservations r USING (tenant_id, reference)
         WHERE p.tenant_id = ? AND p.reference = ?",
    ).bind(tenant).bind(reference).fetch_optional(&mut **tx).await?.ok_or(PostpaidError::NotFound)?;
    let millis = |value| u64::try_from(value).map_err(|_| PostpaidError::Invalid);
    Ok(Pricing {
        rate_micros: millis(rate)?,
        authorized_ms: millis(authorized)?,
        checkpoint_ms: millis(checkpoint)?,
        final_ms: final_ms.map(millis).transpose()?,
        held_minor,
    })
}

pub(super) async fn validate_settlement(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    net_micros: i64,
) -> Result<(), PostpaidError> {
    let pinned = match pricing(tx, tenant, reference).await {
        Ok(pinned) => pinned,
        Err(PostpaidError::NotFound) => return Ok(()),
        Err(error) => return Err(error),
    };
    let elapsed = pinned.final_ms.ok_or(PostpaidError::Conflict)?;
    if prepaid_charge_micros(pinned.rate_micros, Duration::from_millis(elapsed)) != Some(net_micros)
    {
        return Err(PostpaidError::Conflict);
    }
    Ok(())
}

impl Tenancy {
    /// Pins a rate from the trusted tenant retail deck and reserves its first millisecond.
    pub async fn reserve_postpaid_call(
        &self,
        tenant: &str,
        currency: &str,
        reference: Uuid,
        rate_micros: u64,
    ) -> Result<u64, PostpaidError> {
        let stored_rate = i64::try_from(rate_micros)
            .ok()
            .filter(|rate| *rate > 0)
            .ok_or(PostpaidError::Invalid)?;
        if reference.is_nil() {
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
        match pricing(&mut tx, tenant, &reference).await {
            Ok(pinned) if pinned.rate_micros == rate_micros && pinned.final_ms.is_none() => {
                return Ok(pinned.authorized_ms)
            }
            Ok(_) => return Err(PostpaidError::Conflict),
            Err(PostpaidError::NotFound) => {}
            Err(error) => return Err(error),
        }
        if super::reservation(&mut tx, tenant, &reference)
            .await?
            .is_some()
        {
            return Err(PostpaidError::Conflict);
        }
        let net = prepaid_charge_micros(rate_micros, Duration::from_millis(1))
            .ok_or(PostpaidError::Invalid)?;
        reserve_hold(&mut tx, tenant, &reference, net, &credit).await?;
        sqlx::query("INSERT INTO console_postpaid_call_pricing (tenant_id, reference, rate_micros, authorized_ms) VALUES (?, ?, ?, 1)")
            .bind(tenant).bind(reference).bind(stored_rate).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(1)
    }

    /// Checkpoints observed answered time and extends the cumulative deadline within the gross credit limit.
    pub async fn advance_postpaid_call(
        &self,
        tenant: &str,
        reference: Uuid,
        confirmed_ms: u64,
        target_ms: u64,
    ) -> Result<u64, PostpaidError> {
        if target_ms < confirmed_ms || i64::try_from(target_ms).is_err() {
            return Err(PostpaidError::Invalid);
        }
        let reference = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let pinned = pricing(&mut tx, tenant, &reference).await?;
        if pinned.final_ms.is_some() {
            return Err(PostpaidError::Conflict);
        }
        if confirmed_ms > pinned.authorized_ms {
            return Err(PostpaidError::ExceedsReservation);
        }
        let credit = account(&mut *tx, tenant)
            .await?
            .ok_or(PostpaidError::NotFound)?;
        let budget = (credit.limit_minor - credit.exposure_minor()?) + pinned.held_minor;
        let mut authorized = pinned.authorized_ms;
        let mut high = target_ms;
        while authorized < high {
            let mid = authorized + (high - authorized).div_ceil(2);
            let priced = prepaid_charge_micros(pinned.rate_micros, Duration::from_millis(mid))
                .and_then(|net| credit.policy.hold_minor(net).ok());
            if priced.is_some_and(|hold| hold <= budget) {
                authorized = mid;
            } else {
                high = mid - 1;
            }
        }
        if authorized > pinned.authorized_ms {
            let net = prepaid_charge_micros(pinned.rate_micros, Duration::from_millis(authorized))
                .ok_or(PostpaidError::Invalid)?;
            let hold = credit.policy.hold_minor(net)?;
            sqlx::query("UPDATE console_postpaid_accounts SET reserved_minor = reserved_minor + ? WHERE tenant_id = ?")
                .bind(hold - pinned.held_minor).bind(tenant).execute(&mut *tx).await?;
            sqlx::query("UPDATE console_postpaid_reservations SET reserved_micros = ?, held_minor = ? WHERE tenant_id = ? AND reference = ?")
                .bind(net).bind(hold).bind(tenant).bind(&reference).execute(&mut *tx).await?;
        }
        let checkpoint = confirmed_ms.max(pinned.checkpoint_ms);
        if checkpoint != pinned.checkpoint_ms || authorized != pinned.authorized_ms {
            sqlx::query("UPDATE console_postpaid_call_pricing SET authorized_ms = ?, checkpoint_ms = ? WHERE tenant_id = ? AND reference = ?")
                .bind(authorized as i64).bind(checkpoint as i64).bind(tenant).bind(&reference).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(authorized)
    }

    /// Persists the final usage before attempting settlement, so a late CDR cannot lose the measured charge.
    pub async fn finish_postpaid_call(
        &self,
        tenant: &str,
        reference: Uuid,
        elapsed_ms: u64,
    ) -> Result<(), PostpaidError> {
        self.finish_postpaid_usage(tenant, reference, elapsed_ms, false)
            .await
    }

    async fn finish_postpaid_usage(
        &self,
        tenant: &str,
        reference: Uuid,
        elapsed_ms: u64,
        from_checkpoint: bool,
    ) -> Result<(), PostpaidError> {
        let key = reference.to_string();
        let mut tx = self.db.begin_with("BEGIN IMMEDIATE").await?;
        let pinned = pricing(&mut tx, tenant, &key).await?;
        if elapsed_ms > pinned.authorized_ms {
            return Err(PostpaidError::ExceedsReservation);
        }
        if elapsed_ms < pinned.checkpoint_ms
            || pinned
                .final_ms
                .is_some_and(|previous| previous != elapsed_ms)
        {
            return Err(PostpaidError::Conflict);
        }
        if pinned.final_ms.is_none() {
            sqlx::query("UPDATE console_postpaid_call_pricing SET final_ms = ? WHERE tenant_id = ? AND reference = ?")
                .bind(elapsed_ms as i64).bind(tenant).bind(&key).execute(&mut *tx).await?;
        }
        let elapsed = Duration::from_millis(elapsed_ms);
        crate::tenants::margin::save_billed_duration(
            &mut tx,
            tenant,
            &key,
            elapsed,
            from_checkpoint,
        )
        .await?;
        tx.commit().await?;
        let charge =
            prepaid_charge_micros(pinned.rate_micros, elapsed).ok_or(PostpaidError::Invalid)?;
        self.settle_postpaid(tenant, reference, charge).await
    }

    /// Run under the SIP writer lock, after closing interrupted CDRs and before starting listeners.
    pub async fn recover_postpaid_calls(&self, tenant: &str) -> Result<(), PostpaidError> {
        let calls: Vec<(String, i64, bool)> = sqlx::query_as(
            "SELECT p.reference, COALESCE(p.final_ms, p.checkpoint_ms), p.final_ms IS NULL
             FROM console_postpaid_call_pricing p JOIN console_postpaid_reservations r USING (tenant_id, reference)
             WHERE p.tenant_id = ? AND r.charged_micros IS NULL",
        ).bind(tenant).fetch_all(&self.db).await?;
        for (reference, millis, from_checkpoint) in calls {
            let reference = Uuid::parse_str(&reference).map_err(|_| PostpaidError::Invalid)?;
            let elapsed = u64::try_from(millis).map_err(|_| PostpaidError::Invalid)?;
            self.finish_postpaid_usage(tenant, reference, elapsed, from_checkpoint)
                .await?;
        }
        Ok(())
    }
}
