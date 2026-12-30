use std::time::Duration;

use sqlx::{Sqlite, SqlitePool, Transaction};
use uuid::Uuid;

use super::{valid_id, Tenancy};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WholesaleCostBasis {
    pub carrier: String,
    pub currency: String,
    pub micros_per_minute: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum WholesaleCostError {
    #[error("invalid wholesale cost basis")]
    Invalid,
    #[error("too many calls for a complete margin report; narrow the time range")]
    ReportLimit,
    #[error("no billing reservation for this tenant and call")]
    Unreserved,
    #[error("the answering carrier's cost basis is already pinned")]
    Conflict,
    #[error("wholesale cost store unavailable: {0}")]
    Database(#[from] sqlx::Error),
}

mod report;
pub use report::{BilledDuration, MarginLine, MarginReport, MarginStatus, MarginTotals};

pub(super) async fn migrate(db: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_wholesale_cost_basis (
            tenant_id TEXT NOT NULL REFERENCES console_tenants(id), reference TEXT NOT NULL,
            carrier TEXT NOT NULL, currency TEXT NOT NULL,
            micros_per_minute INTEGER NOT NULL CHECK (micros_per_minute >= 0),
            PRIMARY KEY (tenant_id, reference))",
    )
    .execute(db)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS console_wholesale_billed_duration (
            tenant_id TEXT NOT NULL REFERENCES console_tenants(id), reference TEXT NOT NULL,
            seconds INTEGER NOT NULL CHECK (seconds >= 0),
            nanos INTEGER NOT NULL CHECK (nanos BETWEEN 0 AND 999999999),
            from_checkpoint INTEGER NOT NULL CHECK (from_checkpoint IN (0, 1)),
            PRIMARY KEY (tenant_id, reference))",
    )
    .execute(db)
    .await?;
    Ok(())
}

pub(super) async fn save_billed_duration(
    tx: &mut Transaction<'_, Sqlite>,
    tenant: &str,
    reference: &str,
    elapsed: Duration,
    from_checkpoint: bool,
) -> Result<(), sqlx::Error> {
    let seconds =
        i64::try_from(elapsed.as_secs()).map_err(|error| sqlx::Error::Encode(Box::new(error)))?;
    sqlx::query("INSERT INTO console_wholesale_billed_duration (tenant_id, reference, seconds, nanos, from_checkpoint)
                 VALUES (?, ?, ?, ?, ?) ON CONFLICT (tenant_id, reference) DO NOTHING")
        .bind(tenant).bind(reference).bind(seconds).bind(i64::from(elapsed.subsec_nanos())).bind(from_checkpoint)
        .execute(&mut **tx).await?;
    Ok(())
}

impl Tenancy {
    pub async fn wholesale_cost_basis(
        &self,
        tenant: &str,
        reference: Uuid,
    ) -> Result<Option<WholesaleCostBasis>, WholesaleCostError> {
        let row: Option<(String, String, i64)> = sqlx::query_as(
            "SELECT carrier, currency, micros_per_minute FROM console_wholesale_cost_basis
             WHERE tenant_id = ? AND reference = ?",
        )
        .bind(tenant)
        .bind(reference.to_string())
        .fetch_optional(&self.db)
        .await?;
        row.map(|(carrier, currency, rate)| {
            Ok(WholesaleCostBasis {
                carrier,
                currency,
                micros_per_minute: u64::try_from(rate).map_err(|_| WholesaleCostError::Invalid)?,
            })
        })
        .transpose()
    }

    /// Records the trusted SIP answer's carrier quote under the tenant's server-generated CDR ID.
    pub async fn pin_wholesale_cost_basis(
        &self,
        tenant: &str,
        reference: Uuid,
        cost: &WholesaleCostBasis,
    ) -> Result<(), WholesaleCostError> {
        if reference.is_nil()
            || !valid_id(&cost.carrier)
            || cost.currency.len() != 3
            || !cost.currency.bytes().all(|byte| byte.is_ascii_uppercase())
        {
            return Err(WholesaleCostError::Invalid);
        }
        let rate =
            i64::try_from(cost.micros_per_minute).map_err(|_| WholesaleCostError::Invalid)?;
        let key = reference.to_string();
        let inserted = sqlx::query(
            "INSERT INTO console_wholesale_cost_basis (tenant_id, reference, carrier, currency, micros_per_minute)
             SELECT ?, ?, ?, ?, ? WHERE EXISTS (
                SELECT 1 FROM console_prepaid_reservations WHERE tenant_id = ? AND reference = ?
                UNION ALL
                SELECT 1 FROM console_postpaid_reservations WHERE tenant_id = ? AND reference = ?)
             ON CONFLICT (tenant_id, reference) DO NOTHING",
        )
        .bind(tenant).bind(&key).bind(&cost.carrier).bind(&cost.currency).bind(rate)
        .bind(tenant).bind(&key).bind(tenant).bind(&key)
        .execute(&self.db).await?;
        if inserted.rows_affected() == 1 {
            return Ok(());
        }
        match self.wholesale_cost_basis(tenant, reference).await? {
            Some(existing) if existing == *cost => Ok(()),
            Some(_) => Err(WholesaleCostError::Conflict),
            None => Err(WholesaleCostError::Unreserved),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PostpaidPolicy, TenancyConfig};

    #[tokio::test]
    async fn wholesale_cost_basis_is_tenant_scoped_immutable_and_persistent() {
        let dir = std::env::temp_dir().join(format!("rusterisk-cost-{}", Uuid::new_v4()));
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
        let policy = PostpaidPolicy::new(2, 0).unwrap();
        for tenant in ["alpha", "beta"] {
            tenancy
                .configure_postpaid(tenant, "USD", policy, 100)
                .await
                .unwrap();
        }
        let id = Uuid::now_v7();
        let cost = WholesaleCostBasis {
            carrier: "alternate".into(),
            currency: "USD".into(),
            micros_per_minute: 300,
        };
        assert!(matches!(
            tenancy.pin_wholesale_cost_basis("alpha", id, &cost).await,
            Err(WholesaleCostError::Unreserved)
        ));
        tenancy
            .reserve_postpaid_call("alpha", "USD", id, 360)
            .await
            .unwrap();
        let (first, replay) = tokio::join!(
            tenancy.pin_wholesale_cost_basis("alpha", id, &cost),
            tenancy.pin_wholesale_cost_basis("alpha", id, &cost)
        );
        first.unwrap();
        replay.unwrap();
        let other = WholesaleCostBasis {
            micros_per_minute: 130,
            ..cost.clone()
        };
        assert!(matches!(
            tenancy.pin_wholesale_cost_basis("alpha", id, &other).await,
            Err(WholesaleCostError::Conflict)
        ));
        assert_eq!(
            tenancy.wholesale_cost_basis("beta", id).await.unwrap(),
            None
        );
        tenancy
            .reserve_postpaid_call("beta", "USD", id, 360)
            .await
            .unwrap();
        tenancy
            .pin_wholesale_cost_basis("beta", id, &other)
            .await
            .unwrap();
        tenancy.db.close().await;
        drop(tenancy);

        let tenancy = Tenancy::open(&config).await.unwrap();
        assert_eq!(
            tenancy.wholesale_cost_basis("alpha", id).await.unwrap(),
            Some(cost)
        );
        assert_eq!(
            tenancy.wholesale_cost_basis("beta", id).await.unwrap(),
            Some(other)
        );
        tenancy.db.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
