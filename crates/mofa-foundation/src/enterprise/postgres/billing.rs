//! Plan, subscription, billing statement and invoice line persistence.

use async_trait::async_trait;
use mofa_kernel::enterprise::{
    BillingStatement, BillingStore, EnterpriseError, EnterpriseResult, InvoiceLine, Plan,
    PlanPeriod, StatementStatus, Subscription, SubscriptionStatus,
};
use sqlx::Row;
use uuid::Uuid;

use super::{PostgresEnterpriseStore, map_db, parse_currency_str};

fn plan_period_from_str(value: &str) -> EnterpriseResult<PlanPeriod> {
    match value {
        "monthly" => Ok(PlanPeriod::Monthly),
        "yearly" => Ok(PlanPeriod::Yearly),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown plan period: {value}"
        ))),
    }
}

pub(super) fn subscription_status_from_str(value: &str) -> EnterpriseResult<SubscriptionStatus> {
    match value {
        "active" => Ok(SubscriptionStatus::Active),
        "past_due" => Ok(SubscriptionStatus::PastDue),
        "canceled" => Ok(SubscriptionStatus::Canceled),
        "expired" => Ok(SubscriptionStatus::Expired),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown subscription status: {value}"
        ))),
    }
}

fn statement_status_from_str(value: &str) -> EnterpriseResult<StatementStatus> {
    match value {
        "draft" => Ok(StatementStatus::Draft),
        "issued" => Ok(StatementStatus::Issued),
        "paid" => Ok(StatementStatus::Paid),
        "void" => Ok(StatementStatus::Void),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown statement status: {value}"
        ))),
    }
}

fn plan_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<Plan> {
    Ok(Plan {
        id: row.try_get("id").map_err(map_db)?,
        code: row.try_get("code").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        price_minor: row.try_get("price_minor").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        period: plan_period_from_str(row.try_get::<String, _>("period").map_err(map_db)?.as_str())?,
        included_microcredits: row.try_get("included_microcredits").map_err(map_db)?,
        overage_allowed: row.try_get("overage_allowed").map_err(map_db)?,
        quota_limits: row.try_get("quota_limits").map_err(map_db)?,
        features: row.try_get("features").map_err(map_db)?,
        enabled: row.try_get("enabled").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn subscription_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<Subscription> {
    Ok(Subscription {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        plan_id: row.try_get("plan_id").map_err(map_db)?,
        status: subscription_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        current_period_start: row.try_get("current_period_start").map_err(map_db)?,
        current_period_end: row.try_get("current_period_end").map_err(map_db)?,
        auto_renew: row.try_get("auto_renew").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn statement_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<BillingStatement> {
    Ok(BillingStatement {
        id: row.try_get("id").map_err(map_db)?,
        statement_no: row.try_get("statement_no").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        period_start: row.try_get("period_start").map_err(map_db)?,
        period_end: row.try_get("period_end").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        opening_microcredits: row.try_get("opening_microcredits").map_err(map_db)?,
        granted_microcredits: row.try_get("granted_microcredits").map_err(map_db)?,
        topup_microcredits: row.try_get("topup_microcredits").map_err(map_db)?,
        consumed_microcredits: row.try_get("consumed_microcredits").map_err(map_db)?,
        refunded_microcredits: row.try_get("refunded_microcredits").map_err(map_db)?,
        closing_microcredits: row.try_get("closing_microcredits").map_err(map_db)?,
        overage_amount_minor: row.try_get("overage_amount_minor").map_err(map_db)?,
        status: statement_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        issued_at: row.try_get("issued_at").map_err(map_db)?,
        due_at: row.try_get("due_at").map_err(map_db)?,
        paid_at: row.try_get("paid_at").map_err(map_db)?,
        voided_at: row.try_get("voided_at").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
    })
}

fn invoice_line_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<InvoiceLine> {
    Ok(InvoiceLine {
        id: row.try_get("id").map_err(map_db)?,
        statement_id: row.try_get("statement_id").map_err(map_db)?,
        line_type: row.try_get("line_type").map_err(map_db)?,
        description: row.try_get("description").map_err(map_db)?,
        quantity: row.try_get("quantity").map_err(map_db)?,
        unit: row.try_get("unit").map_err(map_db)?,
        amount_microcredits: row.try_get("amount_microcredits").map_err(map_db)?,
        amount_minor: row.try_get("amount_minor").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        ref_id: row.try_get("ref_id").map_err(map_db)?,
        detail: row.try_get("detail").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
    })
}

#[async_trait]
impl BillingStore for PostgresEnterpriseStore {
    async fn create_plan(&self, plan: &Plan) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_plan
                (id, code, name, price_minor, currency, period, included_microcredits,
                 overage_allowed, quota_limits, features, enabled, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
        )
        .bind(plan.id)
        .bind(&plan.code)
        .bind(&plan.name)
        .bind(plan.price_minor)
        .bind(plan.currency.code())
        .bind(plan.period.as_str())
        .bind(plan.included_microcredits)
        .bind(plan.overage_allowed)
        .bind(&plan.quota_limits)
        .bind(&plan.features)
        .bind(plan.enabled)
        .bind(plan.created_at)
        .bind(plan.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_plan(&self, id: Uuid) -> EnterpriseResult<Option<Plan>> {
        let row = sqlx::query("SELECT * FROM mofa_plan WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(plan_from_row).transpose()
    }

    async fn get_plan_by_code(&self, code: &str) -> EnterpriseResult<Option<Plan>> {
        let row = sqlx::query("SELECT * FROM mofa_plan WHERE code = $1")
            .bind(code)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(plan_from_row).transpose()
    }

    async fn list_plans(&self) -> EnterpriseResult<Vec<Plan>> {
        let rows = sqlx::query("SELECT * FROM mofa_plan ORDER BY price_minor, created_at")
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?;
        rows.iter().map(plan_from_row).collect()
    }

    async fn update_plan(&self, plan: &Plan) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_plan
             SET name = $2, price_minor = $3, currency = $4, period = $5,
                 included_microcredits = $6, overage_allowed = $7, quota_limits = $8,
                 features = $9, enabled = $10, updated_at = $11
             WHERE id = $1",
        )
        .bind(plan.id)
        .bind(&plan.name)
        .bind(plan.price_minor)
        .bind(plan.currency.code())
        .bind(plan.period.as_str())
        .bind(plan.included_microcredits)
        .bind(plan.overage_allowed)
        .bind(&plan.quota_limits)
        .bind(&plan.features)
        .bind(plan.enabled)
        .bind(plan.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("plan {}", plan.id)));
        }
        Ok(())
    }

    async fn create_subscription(&self, sub: &Subscription) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_subscription
                (id, tenant_id, user_id, plan_id, status, current_period_start,
                 current_period_end, auto_renew, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(sub.id)
        .bind(sub.tenant_id)
        .bind(sub.user_id)
        .bind(sub.plan_id)
        .bind(sub.status.as_str())
        .bind(sub.current_period_start)
        .bind(sub.current_period_end)
        .bind(sub.auto_renew)
        .bind(sub.created_at)
        .bind(sub.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_subscription(&self, id: Uuid) -> EnterpriseResult<Option<Subscription>> {
        let row = sqlx::query("SELECT * FROM mofa_subscription WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(subscription_from_row).transpose()
    }

    async fn get_active_subscription(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
    ) -> EnterpriseResult<Option<Subscription>> {
        let row = sqlx::query(
            "SELECT * FROM mofa_subscription
             WHERE tenant_id = $1 AND status = 'active' AND user_id IS NOT DISTINCT FROM $2
             ORDER BY created_at DESC LIMIT 1",
        )
        .bind(tenant_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(subscription_from_row).transpose()
    }

    async fn list_subscriptions(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<Subscription>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_subscription WHERE tenant_id = $1 ORDER BY created_at DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(subscription_from_row).collect()
    }

    async fn update_subscription(&self, sub: &Subscription) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_subscription
             SET status = $2, current_period_start = $3, current_period_end = $4,
                 auto_renew = $5, updated_at = $6
             WHERE id = $1",
        )
        .bind(sub.id)
        .bind(sub.status.as_str())
        .bind(sub.current_period_start)
        .bind(sub.current_period_end)
        .bind(sub.auto_renew)
        .bind(sub.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!(
                "subscription {}",
                sub.id
            )));
        }
        Ok(())
    }

    async fn create_statement(&self, statement: &BillingStatement) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_billing_statement
                (id, statement_no, tenant_id, user_id, period_start, period_end, currency,
                 opening_microcredits, granted_microcredits, topup_microcredits,
                 consumed_microcredits, refunded_microcredits, closing_microcredits,
                 overage_amount_minor, status, issued_at, due_at, paid_at, voided_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                     $16, $17, $18, $19, $20)",
        )
        .bind(statement.id)
        .bind(&statement.statement_no)
        .bind(statement.tenant_id)
        .bind(statement.user_id)
        .bind(statement.period_start)
        .bind(statement.period_end)
        .bind(statement.currency.code())
        .bind(statement.opening_microcredits)
        .bind(statement.granted_microcredits)
        .bind(statement.topup_microcredits)
        .bind(statement.consumed_microcredits)
        .bind(statement.refunded_microcredits)
        .bind(statement.closing_microcredits)
        .bind(statement.overage_amount_minor)
        .bind(statement.status.as_str())
        .bind(statement.issued_at)
        .bind(statement.due_at)
        .bind(statement.paid_at)
        .bind(statement.voided_at)
        .bind(statement.created_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_statement(&self, id: Uuid) -> EnterpriseResult<Option<BillingStatement>> {
        let row = sqlx::query("SELECT * FROM mofa_billing_statement WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(statement_from_row).transpose()
    }

    async fn get_statement_by_no(
        &self,
        statement_no: &str,
    ) -> EnterpriseResult<Option<BillingStatement>> {
        let row = sqlx::query("SELECT * FROM mofa_billing_statement WHERE statement_no = $1")
            .bind(statement_no)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(statement_from_row).transpose()
    }

    async fn list_statements(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<BillingStatement>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_billing_statement WHERE tenant_id = $1
             ORDER BY period_start DESC, created_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(tenant_id)
        .bind(limit.clamp(1, 1000))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(statement_from_row).collect()
    }

    async fn update_statement(&self, statement: &BillingStatement) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_billing_statement
             SET status = $2, issued_at = $3, due_at = $4, paid_at = $5, voided_at = $6
             WHERE id = $1",
        )
        .bind(statement.id)
        .bind(statement.status.as_str())
        .bind(statement.issued_at)
        .bind(statement.due_at)
        .bind(statement.paid_at)
        .bind(statement.voided_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!(
                "statement {}",
                statement.id
            )));
        }
        Ok(())
    }

    async fn add_invoice_line(&self, line: &InvoiceLine) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_invoice_line
                (id, statement_id, line_type, description, quantity, unit,
                 amount_microcredits, amount_minor, currency, ref_id, detail, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(line.id)
        .bind(line.statement_id)
        .bind(&line.line_type)
        .bind(&line.description)
        .bind(line.quantity)
        .bind(&line.unit)
        .bind(line.amount_microcredits)
        .bind(line.amount_minor)
        .bind(line.currency.code())
        .bind(&line.ref_id)
        .bind(&line.detail)
        .bind(line.created_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_invoice_lines(&self, statement_id: Uuid) -> EnterpriseResult<Vec<InvoiceLine>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_invoice_line WHERE statement_id = $1 ORDER BY created_at, line_type",
        )
        .bind(statement_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(invoice_line_from_row).collect()
    }
}
