//! Model pricing and currency conversion rate persistence.

use async_trait::async_trait;
use mofa_kernel::enterprise::{
    CreditRate, EnterpriseError, EnterpriseResult, PriceRule, PricingStore,
};
use sqlx::Row;
use uuid::Uuid;

use super::{PostgresEnterpriseStore, map_db, parse_currency_str};

fn price_rule_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<PriceRule> {
    Ok(PriceRule {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        provider: row.try_get("provider").map_err(map_db)?,
        model_pattern: row.try_get("model_pattern").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        input_price_micros_per_1k: row.try_get("input_price_micros_per_1k").map_err(map_db)?,
        output_price_micros_per_1k: row.try_get("output_price_micros_per_1k").map_err(map_db)?,
        cached_input_price_micros_per_1k: row
            .try_get("cached_input_price_micros_per_1k")
            .map_err(map_db)?,
        effective_from: row.try_get("effective_from").map_err(map_db)?,
        effective_to: row.try_get("effective_to").map_err(map_db)?,
        enabled: row.try_get("enabled").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn credit_rate_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<CreditRate> {
    Ok(CreditRate {
        id: row.try_get("id").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        microcredits_per_fiat_unit: row.try_get("microcredits_per_fiat_unit").map_err(map_db)?,
        effective_from: row.try_get("effective_from").map_err(map_db)?,
        effective_to: row.try_get("effective_to").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

#[async_trait]
impl PricingStore for PostgresEnterpriseStore {
    async fn create_price_rule(&self, rule: &PriceRule) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_model_price
                (id, tenant_id, provider, model_pattern, currency,
                 input_price_micros_per_1k, output_price_micros_per_1k,
                 cached_input_price_micros_per_1k, effective_from, effective_to,
                 enabled, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(rule.id)
        .bind(rule.tenant_id)
        .bind(&rule.provider)
        .bind(&rule.model_pattern)
        .bind(rule.currency.code())
        .bind(rule.input_price_micros_per_1k)
        .bind(rule.output_price_micros_per_1k)
        .bind(rule.cached_input_price_micros_per_1k)
        .bind(rule.effective_from)
        .bind(rule.effective_to)
        .bind(rule.enabled)
        .bind(rule.created_at)
        .bind(rule.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn update_price_rule(&self, rule: &PriceRule) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_model_price
             SET provider = $2, model_pattern = $3, currency = $4,
                 input_price_micros_per_1k = $5, output_price_micros_per_1k = $6,
                 cached_input_price_micros_per_1k = $7, effective_from = $8,
                 effective_to = $9, enabled = $10, updated_at = $11
             WHERE id = $1",
        )
        .bind(rule.id)
        .bind(&rule.provider)
        .bind(&rule.model_pattern)
        .bind(rule.currency.code())
        .bind(rule.input_price_micros_per_1k)
        .bind(rule.output_price_micros_per_1k)
        .bind(rule.cached_input_price_micros_per_1k)
        .bind(rule.effective_from)
        .bind(rule.effective_to)
        .bind(rule.enabled)
        .bind(rule.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("price rule {}", rule.id)));
        }
        Ok(())
    }

    async fn delete_price_rule(&self, id: Uuid) -> EnterpriseResult<bool> {
        let result = sqlx::query("DELETE FROM mofa_model_price WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(map_db)?;
        Ok(result.rows_affected() > 0)
    }

    async fn get_price_rule(&self, id: Uuid) -> EnterpriseResult<Option<PriceRule>> {
        let row = sqlx::query("SELECT * FROM mofa_model_price WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(price_rule_from_row).transpose()
    }

    async fn list_price_rules(&self, tenant_id: Option<Uuid>) -> EnterpriseResult<Vec<PriceRule>> {
        let rows = if let Some(tenant_id) = tenant_id {
            sqlx::query(
                "SELECT * FROM mofa_model_price
                 WHERE tenant_id IS NULL OR tenant_id = $1
                 ORDER BY provider, model_pattern, effective_from DESC",
            )
            .bind(tenant_id)
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        } else {
            sqlx::query(
                "SELECT * FROM mofa_model_price
                 WHERE tenant_id IS NULL
                 ORDER BY provider, model_pattern, effective_from DESC",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        };
        rows.iter().map(price_rule_from_row).collect()
    }

    async fn create_credit_rate(&self, rate: &CreditRate) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_credit_rate
                (id, currency, microcredits_per_fiat_unit, effective_from,
                 effective_to, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(rate.id)
        .bind(rate.currency.code())
        .bind(rate.microcredits_per_fiat_unit)
        .bind(rate.effective_from)
        .bind(rate.effective_to)
        .bind(rate.created_at)
        .bind(rate.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_credit_rates(
        &self,
        currency: Option<mofa_kernel::enterprise::Currency>,
    ) -> EnterpriseResult<Vec<CreditRate>> {
        let rows = if let Some(currency) = currency {
            sqlx::query(
                "SELECT * FROM mofa_credit_rate WHERE currency = $1
                 ORDER BY effective_from DESC",
            )
            .bind(currency.code())
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        } else {
            sqlx::query("SELECT * FROM mofa_credit_rate ORDER BY currency, effective_from DESC")
                .fetch_all(&self.pool)
                .await
                .map_err(map_db)?
        };
        rows.iter().map(credit_rate_from_row).collect()
    }
}
