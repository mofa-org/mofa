//! Usage ledger and persistent budget persistence.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    BillingStatus, BudgetPeriod, BudgetRule, BudgetScopeType, EnterpriseError, EnterpriseResult,
    TokenSource, UsageFilter, UsageGroupBy, UsageGroupRow, UsageRecord, UsageStatus, UsageStore,
    UsageSummary,
};
use sqlx::{Postgres, QueryBuilder, Row};
use uuid::Uuid;

use super::{PostgresEnterpriseStore, map_db, parse_currency_str};

fn token_source_from_str(value: &str) -> EnterpriseResult<TokenSource> {
    match value {
        "provider" => Ok(TokenSource::Provider),
        "tokenizer" => Ok(TokenSource::Tokenizer),
        "estimated" => Ok(TokenSource::Estimated),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown token source: {value}"
        ))),
    }
}

fn billing_status_from_str(value: &str) -> EnterpriseResult<BillingStatus> {
    match value {
        "pending" => Ok(BillingStatus::Pending),
        "settled" => Ok(BillingStatus::Settled),
        "released" => Ok(BillingStatus::Released),
        "failed" => Ok(BillingStatus::Failed),
        "shortfall" => Ok(BillingStatus::Shortfall),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown billing status: {value}"
        ))),
    }
}

fn usage_status_from_str(value: &str) -> EnterpriseResult<UsageStatus> {
    match value {
        "success" => Ok(UsageStatus::Success),
        "failed" => Ok(UsageStatus::Failed),
        "cancelled" => Ok(UsageStatus::Cancelled),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown usage status: {value}"
        ))),
    }
}

fn scope_type_from_str(value: &str) -> EnterpriseResult<BudgetScopeType> {
    match value {
        "tenant" => Ok(BudgetScopeType::Tenant),
        "user" => Ok(BudgetScopeType::User),
        "agent" => Ok(BudgetScopeType::Agent),
        "session" => Ok(BudgetScopeType::Session),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown budget scope: {value}"
        ))),
    }
}

fn budget_period_from_str(value: &str) -> EnterpriseResult<BudgetPeriod> {
    match value {
        "session" => Ok(BudgetPeriod::Session),
        "daily" => Ok(BudgetPeriod::Daily),
        "monthly" => Ok(BudgetPeriod::Monthly),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown budget period: {value}"
        ))),
    }
}

fn usage_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<UsageRecord> {
    Ok(UsageRecord {
        id: row.try_get("id").map_err(map_db)?,
        request_id: row.try_get("request_id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        agent_id: row.try_get("agent_id").map_err(map_db)?,
        session_id: row.try_get("session_id").map_err(map_db)?,
        provider: row.try_get("provider").map_err(map_db)?,
        model: row.try_get("model").map_err(map_db)?,
        prompt_tokens: row.try_get::<i32, _>("prompt_tokens").map_err(map_db)? as u32,
        completion_tokens: row.try_get::<i32, _>("completion_tokens").map_err(map_db)? as u32,
        cached_tokens: row.try_get::<i32, _>("cached_tokens").map_err(map_db)? as u32,
        reasoning_tokens: row.try_get::<i32, _>("reasoning_tokens").map_err(map_db)? as u32,
        total_tokens: row.try_get::<i32, _>("total_tokens").map_err(map_db)? as u32,
        price_id: row.try_get("price_id").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        credit_rate_snapshot: row.try_get("credit_rate_snapshot").map_err(map_db)?,
        input_microcredits: row.try_get("input_microcredits").map_err(map_db)?,
        output_microcredits: row.try_get("output_microcredits").map_err(map_db)?,
        total_microcredits: row.try_get("total_microcredits").map_err(map_db)?,
        token_source: token_source_from_str(
            row.try_get::<String, _>("token_source")
                .map_err(map_db)?
                .as_str(),
        )?,
        billing_status: billing_status_from_str(
            row.try_get::<String, _>("billing_status")
                .map_err(map_db)?
                .as_str(),
        )?,
        status: usage_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        error_message: row.try_get("error_message").map_err(map_db)?,
        hold_id: row.try_get("hold_id").map_err(map_db)?,
        occurred_at: row.try_get("occurred_at").map_err(map_db)?,
    })
}

fn budget_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<BudgetRule> {
    Ok(BudgetRule {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        scope_type: scope_type_from_str(
            row.try_get::<String, _>("scope_type")
                .map_err(map_db)?
                .as_str(),
        )?,
        scope_id: row.try_get("scope_id").map_err(map_db)?,
        period: budget_period_from_str(
            row.try_get::<String, _>("period").map_err(map_db)?.as_str(),
        )?,
        max_microcredits: row.try_get("max_microcredits").map_err(map_db)?,
        max_tokens: row
            .try_get::<Option<i64>, _>("max_tokens")
            .map_err(map_db)?
            .map(|v| v.max(0) as u64),
        enabled: row.try_get("enabled").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn push_usage_filters(qb: &mut QueryBuilder<'_, Postgres>, filter: &UsageFilter) {
    if let Some(tenant_id) = filter.tenant_id {
        qb.push(" AND tenant_id = ").push_bind(tenant_id);
    }
    if let Some(user_id) = filter.user_id {
        qb.push(" AND user_id = ").push_bind(user_id);
    }
    if let Some(agent_id) = &filter.agent_id {
        qb.push(" AND agent_id = ").push_bind(agent_id.clone());
    }
    if let Some(provider) = &filter.provider {
        qb.push(" AND provider = ").push_bind(provider.clone());
    }
    if let Some(model) = &filter.model {
        qb.push(" AND model = ").push_bind(model.clone());
    }
    if let Some(status) = filter.status {
        qb.push(" AND status = ").push_bind(status.as_str());
    }
    if let Some(billing_status) = filter.billing_status {
        qb.push(" AND billing_status = ")
            .push_bind(billing_status.as_str());
    }
    if let Some(from) = filter.from {
        qb.push(" AND occurred_at >= ").push_bind(from);
    }
    if let Some(to) = filter.to {
        qb.push(" AND occurred_at < ").push_bind(to);
    }
}

#[async_trait]
impl UsageStore for PostgresEnterpriseStore {
    async fn insert_usage(&self, usage: &UsageRecord) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_usage_record
                (id, request_id, tenant_id, user_id, agent_id, session_id, provider, model,
                 prompt_tokens, completion_tokens, cached_tokens, reasoning_tokens, total_tokens,
                 price_id, currency, credit_rate_snapshot, input_microcredits, output_microcredits,
                 total_microcredits, token_source, billing_status, status, error_message,
                 hold_id, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                     $17, $18, $19, $20, $21, $22, $23, $24, $25)
             ON CONFLICT (request_id) DO NOTHING",
        )
        .bind(usage.id)
        .bind(&usage.request_id)
        .bind(usage.tenant_id)
        .bind(usage.user_id)
        .bind(&usage.agent_id)
        .bind(&usage.session_id)
        .bind(&usage.provider)
        .bind(&usage.model)
        .bind(usage.prompt_tokens as i32)
        .bind(usage.completion_tokens as i32)
        .bind(usage.cached_tokens as i32)
        .bind(usage.reasoning_tokens as i32)
        .bind(usage.total_tokens as i32)
        .bind(usage.price_id)
        .bind(usage.currency.code())
        .bind(usage.credit_rate_snapshot)
        .bind(usage.input_microcredits)
        .bind(usage.output_microcredits)
        .bind(usage.total_microcredits)
        .bind(usage.token_source.as_str())
        .bind(usage.billing_status.as_str())
        .bind(usage.status.as_str())
        .bind(&usage.error_message)
        .bind(usage.hold_id)
        .bind(usage.occurred_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_usage(&self, filter: &UsageFilter) -> EnterpriseResult<Vec<UsageRecord>> {
        let mut qb: QueryBuilder<Postgres> =
            QueryBuilder::new("SELECT * FROM mofa_usage_record WHERE 1=1");
        push_usage_filters(&mut qb, filter);
        qb.push(" ORDER BY occurred_at DESC, id LIMIT ")
            .push_bind(filter.limit.unwrap_or(100).clamp(1, 1000))
            .push(" OFFSET ")
            .push_bind(filter.offset.unwrap_or(0).max(0));
        let rows = qb.build().fetch_all(&self.pool).await.map_err(map_db)?;
        rows.iter().map(usage_from_row).collect()
    }

    async fn summarize_usage(&self, filter: &UsageFilter) -> EnterpriseResult<UsageSummary> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT COUNT(*)::BIGINT AS total_calls,
                    COUNT(*) FILTER (WHERE status = 'success')::BIGINT AS success_calls,
                    COUNT(*) FILTER (WHERE status <> 'success')::BIGINT AS failed_calls,
                    COALESCE(SUM(prompt_tokens), 0)::BIGINT AS prompt_tokens,
                    COALESCE(SUM(completion_tokens), 0)::BIGINT AS completion_tokens,
                    COALESCE(SUM(total_tokens), 0)::BIGINT AS total_tokens,
                    COALESCE(SUM(total_microcredits), 0)::BIGINT AS total_microcredits
             FROM mofa_usage_record WHERE 1=1",
        );
        push_usage_filters(&mut qb, filter);
        let row = qb.build().fetch_one(&self.pool).await.map_err(map_db)?;
        Ok(UsageSummary {
            total_calls: row.try_get("total_calls").map_err(map_db)?,
            success_calls: row.try_get("success_calls").map_err(map_db)?,
            failed_calls: row.try_get("failed_calls").map_err(map_db)?,
            prompt_tokens: row.try_get("prompt_tokens").map_err(map_db)?,
            completion_tokens: row.try_get("completion_tokens").map_err(map_db)?,
            total_tokens: row.try_get("total_tokens").map_err(map_db)?,
            total_microcredits: row.try_get("total_microcredits").map_err(map_db)?,
        })
    }

    async fn usage_by_group(
        &self,
        filter: &UsageFilter,
        group_by: UsageGroupBy,
    ) -> EnterpriseResult<Vec<UsageGroupRow>> {
        let key_expr = match group_by {
            UsageGroupBy::Model => "model",
            UsageGroupBy::User => "COALESCE(user_id::text, '')",
            UsageGroupBy::Day => "TO_CHAR(occurred_at AT TIME ZONE 'UTC', 'YYYY-MM-DD')",
            _ => "model",
        };
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(format!(
            "SELECT {key_expr} AS group_key,
                    COUNT(*)::BIGINT AS total_calls,
                    COUNT(*) FILTER (WHERE status = 'success')::BIGINT AS success_calls,
                    COUNT(*) FILTER (WHERE status <> 'success')::BIGINT AS failed_calls,
                    COALESCE(SUM(prompt_tokens), 0)::BIGINT AS prompt_tokens,
                    COALESCE(SUM(completion_tokens), 0)::BIGINT AS completion_tokens,
                    COALESCE(SUM(total_tokens), 0)::BIGINT AS total_tokens,
                    COALESCE(SUM(total_microcredits), 0)::BIGINT AS total_microcredits
             FROM mofa_usage_record WHERE 1=1"
        ));
        push_usage_filters(&mut qb, filter);
        qb.push(format!(" GROUP BY {key_expr} ORDER BY group_key"));
        let rows = qb.build().fetch_all(&self.pool).await.map_err(map_db)?;
        let mut result = Vec::with_capacity(rows.len());
        for row in &rows {
            result.push(UsageGroupRow {
                key: row.try_get("group_key").map_err(map_db)?,
                summary: UsageSummary {
                    total_calls: row.try_get("total_calls").map_err(map_db)?,
                    success_calls: row.try_get("success_calls").map_err(map_db)?,
                    failed_calls: row.try_get("failed_calls").map_err(map_db)?,
                    prompt_tokens: row.try_get("prompt_tokens").map_err(map_db)?,
                    completion_tokens: row.try_get("completion_tokens").map_err(map_db)?,
                    total_tokens: row.try_get("total_tokens").map_err(map_db)?,
                    total_microcredits: row.try_get("total_microcredits").map_err(map_db)?,
                },
            });
        }
        Ok(result)
    }

    async fn usage_totals_since(
        &self,
        tenant_id: Option<Uuid>,
        user_id: Option<Uuid>,
        agent_id: Option<String>,
        session_id: Option<String>,
        since: DateTime<Utc>,
    ) -> EnterpriseResult<(i64, i64)> {
        let mut qb: QueryBuilder<Postgres> = QueryBuilder::new(
            "SELECT COALESCE(SUM(total_microcredits), 0)::BIGINT AS microcredits,
                    COALESCE(SUM(total_tokens), 0)::BIGINT AS tokens
             FROM mofa_usage_record WHERE occurred_at >= ",
        );
        qb.push_bind(since);
        if let Some(tenant_id) = tenant_id {
            qb.push(" AND tenant_id = ").push_bind(tenant_id);
        }
        if let Some(user_id) = user_id {
            qb.push(" AND user_id = ").push_bind(user_id);
        }
        if let Some(agent_id) = agent_id {
            qb.push(" AND agent_id = ").push_bind(agent_id);
        }
        if let Some(session_id) = session_id {
            qb.push(" AND session_id = ").push_bind(session_id);
        }
        let row = qb.build().fetch_one(&self.pool).await.map_err(map_db)?;
        Ok((
            row.try_get("microcredits").map_err(map_db)?,
            row.try_get("tokens").map_err(map_db)?,
        ))
    }

    async fn upsert_budget(&self, rule: &BudgetRule) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_budget
                (id, tenant_id, scope_type, scope_id, period, max_microcredits,
                 max_tokens, enabled, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
             ON CONFLICT (tenant_id, scope_type, scope_id, period) DO UPDATE
             SET max_microcredits = EXCLUDED.max_microcredits,
                 max_tokens = EXCLUDED.max_tokens,
                 enabled = EXCLUDED.enabled,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(rule.id)
        .bind(rule.tenant_id)
        .bind(rule.scope_type.as_str())
        .bind(&rule.scope_id)
        .bind(rule.period.as_str())
        .bind(rule.max_microcredits)
        .bind(rule.max_tokens.map(|v| v.min(i64::MAX as u64) as i64))
        .bind(rule.enabled)
        .bind(rule.created_at)
        .bind(rule.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_budgets(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<BudgetRule>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_budget WHERE tenant_id = $1 ORDER BY scope_type, scope_id, period",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(budget_from_row).collect()
    }

    async fn delete_budget(&self, id: Uuid) -> EnterpriseResult<bool> {
        let result = sqlx::query("DELETE FROM mofa_budget WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(map_db)?;
        Ok(result.rows_affected() > 0)
    }
}
