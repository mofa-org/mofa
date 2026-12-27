//! Plans, subscriptions, statement generation and statement state machine.

use std::sync::Arc;

use super::random_hex;
use chrono::{DateTime, Duration, Months, Utc};
use mofa_kernel::enterprise::{
    ApplyCreditRequest, BillingStatement, BillingStore, CreditOwnerType, CreditRate,
    EnterpriseError, EnterpriseResult, EnterpriseStore, InvoiceLine, LedgerType, Plan, PlanPeriod,
    StatementStatus, Subscription, SubscriptionStatus, TransactionFilter,
};
use uuid::Uuid;

/// Billing service: plans, subscriptions, statements and invoice lines.
#[derive(Clone)]
pub struct BillingService {
    store: Arc<dyn EnterpriseStore>,
}

impl BillingService {
    /// Create a billing service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self { store }
    }

    /// Create a plan.
    pub async fn create_plan(&self, plan: Plan) -> EnterpriseResult<Plan> {
        self.store.create_plan(&plan).await?;
        Ok(plan)
    }

    /// Fetch a plan by ID.
    pub async fn get_plan(&self, id: Uuid) -> EnterpriseResult<Plan> {
        self.store
            .get_plan(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("plan {id}")))
    }

    /// List all plans.
    pub async fn list_plans(&self) -> EnterpriseResult<Vec<Plan>> {
        self.store.list_plans().await
    }

    /// Update a plan.
    pub async fn update_plan(&self, plan: &Plan) -> EnterpriseResult<()> {
        self.store.update_plan(plan).await
    }

    /// Subscribe a tenant (or user within the tenant) to a plan and grant the
    /// plan's included credits for the first period.
    pub async fn subscribe(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        plan_code: &str,
        auto_renew: bool,
    ) -> EnterpriseResult<Subscription> {
        let tenant = self
            .store
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {tenant_id}")))?;
        let plan = self
            .store
            .get_plan_by_code(&plan_code.trim().to_lowercase())
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("plan {plan_code}")))?;
        if !plan.enabled {
            return Err(EnterpriseError::InvalidInput(
                "plan is disabled".to_string(),
            ));
        }
        if plan.currency != tenant.billing_currency {
            return Err(EnterpriseError::InvalidInput(format!(
                "plan currency {} does not match tenant billing currency {}",
                plan.currency, tenant.billing_currency
            )));
        }
        if let Some(uid) = user_id {
            let user = self
                .store
                .get_user(uid)
                .await?
                .ok_or_else(|| EnterpriseError::NotFound(format!("user {uid}")))?;
            if user.tenant_id != tenant_id {
                return Err(EnterpriseError::Forbidden(
                    "user belongs to a different tenant".to_string(),
                ));
            }
        }
        if self
            .store
            .get_active_subscription(tenant_id, user_id)
            .await?
            .is_some()
        {
            return Err(EnterpriseError::AlreadyExists(
                "an active subscription already exists for this scope".to_string(),
            ));
        }

        let now = Utc::now();
        let period_end = add_period(now, plan.period)?;
        let subscription = Subscription {
            id: Uuid::now_v7(),
            tenant_id,
            user_id,
            plan_id: plan.id,
            status: SubscriptionStatus::Active,
            current_period_start: now,
            current_period_end: period_end,
            auto_renew,
            created_at: now,
            updated_at: now,
        };
        self.store.create_subscription(&subscription).await?;
        self.grant_period_credits(&subscription, &plan, now).await?;
        Ok(subscription)
    }

    /// Fetch the active subscription for a tenant/user scope.
    pub async fn current_subscription(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
    ) -> EnterpriseResult<Option<Subscription>> {
        self.store.get_active_subscription(tenant_id, user_id).await
    }

    /// List all subscriptions of a tenant.
    pub async fn list_subscriptions(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<Subscription>> {
        self.store.list_subscriptions(tenant_id).await
    }

    /// Fetch a subscription by ID.
    pub async fn get_subscription(&self, id: Uuid) -> EnterpriseResult<Subscription> {
        self.store
            .get_subscription(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("subscription {id}")))
    }

    /// Renew an active subscription, advancing its period and granting the
    /// included credits idempotently for the new period.
    pub async fn renew_subscription(
        &self,
        subscription_id: Uuid,
    ) -> EnterpriseResult<Subscription> {
        let mut sub = self.get_subscription(subscription_id).await?;
        if sub.status != SubscriptionStatus::Active {
            return Err(EnterpriseError::InvalidInput(
                "only active subscriptions can be renewed".to_string(),
            ));
        }
        let plan = self.get_plan(sub.plan_id).await?;
        let now = Utc::now();
        let new_start = sub.current_period_end;
        let new_end = add_period(new_start, plan.period)?;
        sub.current_period_start = new_start;
        sub.current_period_end = new_end;
        sub.updated_at = now;
        self.store.update_subscription(&sub).await?;
        self.grant_period_credits(&sub, &plan, now).await?;
        Ok(sub)
    }

    /// Cancel a subscription. When `at_period_end` is true only auto-renew is
    /// disabled; otherwise the subscription becomes canceled immediately.
    pub async fn cancel_subscription(
        &self,
        subscription_id: Uuid,
        at_period_end: bool,
    ) -> EnterpriseResult<Subscription> {
        let mut sub = self.get_subscription(subscription_id).await?;
        if sub.status == SubscriptionStatus::Canceled || sub.status == SubscriptionStatus::Expired {
            return Ok(sub);
        }
        if at_period_end {
            sub.auto_renew = false;
        } else {
            sub.status = SubscriptionStatus::Canceled;
            sub.auto_renew = false;
        }
        sub.updated_at = Utc::now();
        self.store.update_subscription(&sub).await?;
        Ok(sub)
    }

    /// Generate a draft billing statement for a scope and period.
    ///
    /// Opening/closing balances are computed from the immutable ledger;
    /// per-type totals come from ledger transaction types and overage is
    /// derived from the active plan's included credits.
    pub async fn generate_statement(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        period_start: DateTime<Utc>,
        period_end: DateTime<Utc>,
    ) -> EnterpriseResult<BillingStatement> {
        if period_end <= period_start {
            return Err(EnterpriseError::InvalidInput(
                "period_end must be after period_start".to_string(),
            ));
        }
        let tenant = self
            .store
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {tenant_id}")))?;
        let currency = tenant.billing_currency;

        let mut filter = TransactionFilter {
            tenant_id: Some(tenant_id),
            limit: Some(1000),
            offset: Some(0),
            ..Default::default()
        };
        if let Some(uid) = user_id {
            filter.owner_type = Some(CreditOwnerType::User);
            filter.owner_id = Some(uid);
        }
        let transactions = self.fetch_all_transactions(&filter).await?;

        let mut opening: i64 = 0;
        let mut period_delta: i64 = 0;
        let mut granted: i64 = 0;
        let mut topup: i64 = 0;
        let mut consumed_negative: i64 = 0;
        let mut refunded_negative: i64 = 0;

        for tx in &transactions {
            if tx.created_at < period_start {
                opening = opening
                    .checked_add(tx.amount_microcredits)
                    .ok_or_else(|| EnterpriseError::Storage("balance overflow".to_string()))?;
                continue;
            }
            if tx.created_at >= period_end {
                continue;
            }
            let amount = tx.amount_microcredits;
            match tx.tx_type {
                LedgerType::Grant | LedgerType::PlanGrant if amount > 0 => {
                    granted = granted.saturating_add(amount);
                }
                LedgerType::Topup if amount > 0 => {
                    topup = topup.saturating_add(amount);
                }
                LedgerType::Consume if amount < 0 => {
                    consumed_negative = consumed_negative.saturating_add(amount);
                }
                LedgerType::Refund if amount < 0 => {
                    refunded_negative = refunded_negative.saturating_add(amount);
                }
                _ => {}
            }
            period_delta = period_delta
                .checked_add(amount)
                .ok_or_else(|| EnterpriseError::Storage("balance overflow".to_string()))?;
        }
        let closing = opening
            .checked_add(period_delta)
            .ok_or_else(|| EnterpriseError::Storage("balance overflow".to_string()))?;
        let consumed = consumed_negative.saturating_neg();
        let refunded = refunded_negative.saturating_neg();

        let rate_now = active_rate(
            &self.store.list_credit_rates(Some(currency)).await?,
            currency,
            period_end,
        )
        .map(|r| r.microcredits_per_fiat_unit);

        let subscription = self
            .store
            .get_active_subscription(tenant_id, user_id)
            .await?;
        let mut overage_amount_minor = 0i64;
        let mut plan_info: Option<(Subscription, Plan)> = None;
        if let Some(sub) = subscription
            && let Ok(plan) = self.get_plan(sub.plan_id).await
        {
            if plan.overage_allowed && consumed > plan.included_microcredits {
                let overage_credits = consumed - plan.included_microcredits;
                let rate = rate_now.ok_or_else(|| {
                    EnterpriseError::InvalidInput(format!(
                        "no active credit rate for {currency} at statement period end"
                    ))
                })?;
                overage_amount_minor = credits_to_minor_ceil(overage_credits, rate)?;
                plan_info = Some((sub.clone(), plan.clone()));
            } else if !plan.overage_allowed && consumed > plan.included_microcredits {
                plan_info = Some((sub.clone(), plan.clone()));
            } else {
                plan_info = Some((sub.clone(), plan));
            }
        }

        let now = Utc::now();
        let statement_id = Uuid::now_v7();
        let short = random_hex(4).to_uppercase();
        let statement_no = format!("STMT-{}-{}", period_end.format("%Y%m%d"), short);
        let statement = BillingStatement {
            id: statement_id,
            statement_no: statement_no.clone(),
            tenant_id,
            user_id,
            period_start,
            period_end,
            currency,
            opening_microcredits: opening,
            granted_microcredits: granted,
            topup_microcredits: topup,
            consumed_microcredits: consumed,
            refunded_microcredits: refunded,
            closing_microcredits: closing,
            overage_amount_minor,
            status: StatementStatus::Draft,
            issued_at: None,
            due_at: None,
            paid_at: None,
            voided_at: None,
            created_at: now,
        };
        self.store.create_statement(&statement).await?;

        if consumed > 0 {
            let amount_minor = match rate_now {
                Some(rate) => credits_to_minor_ceil(consumed, rate)?,
                None => 0,
            };
            self.store
                .add_invoice_line(&InvoiceLine {
                    id: Uuid::now_v7(),
                    statement_id,
                    line_type: "usage".to_string(),
                    description: format!("LLM usage for period ending {}", period_end.date_naive()),
                    quantity: consumed,
                    unit: "microcredits".to_string(),
                    amount_microcredits: consumed,
                    amount_minor,
                    currency,
                    ref_id: None,
                    detail: None,
                    created_at: now,
                })
                .await?;
        }
        if let Some((sub, plan)) = &plan_info {
            self.store
                .add_invoice_line(&InvoiceLine {
                    id: Uuid::now_v7(),
                    statement_id,
                    line_type: "subscription".to_string(),
                    description: format!("Plan {} ({})", plan.code, plan.name),
                    quantity: 1,
                    unit: "period".to_string(),
                    amount_microcredits: plan.included_microcredits,
                    amount_minor: plan.price_minor,
                    currency,
                    ref_id: Some(sub.id.to_string()),
                    detail: None,
                    created_at: now,
                })
                .await?;
        }
        if topup > 0 {
            let amount_minor = match rate_now {
                Some(rate) => credits_to_minor_ceil(topup, rate)?,
                None => 0,
            };
            self.store
                .add_invoice_line(&InvoiceLine {
                    id: Uuid::now_v7(),
                    statement_id,
                    line_type: "topup".to_string(),
                    description: "Credit top-ups".to_string(),
                    quantity: topup,
                    unit: "microcredits".to_string(),
                    amount_microcredits: topup,
                    amount_minor,
                    currency,
                    ref_id: None,
                    detail: None,
                    created_at: now,
                })
                .await?;
        }
        if refunded > 0 {
            let amount_minor = match rate_now {
                Some(rate) => credits_to_minor_ceil(refunded, rate)?,
                None => 0,
            };
            self.store
                .add_invoice_line(&InvoiceLine {
                    id: Uuid::now_v7(),
                    statement_id,
                    line_type: "refund".to_string(),
                    description: "Credit refunds".to_string(),
                    quantity: refunded,
                    unit: "microcredits".to_string(),
                    amount_microcredits: -refunded,
                    amount_minor: -amount_minor,
                    currency,
                    ref_id: None,
                    detail: None,
                    created_at: now,
                })
                .await?;
        }

        Ok(statement)
    }

    /// Fetch a statement by ID.
    pub async fn get_statement(&self, id: Uuid) -> EnterpriseResult<BillingStatement> {
        self.store
            .get_statement(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("statement {id}")))
    }

    /// List statements of a tenant.
    pub async fn list_statements(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<BillingStatement>> {
        self.store.list_statements(tenant_id, limit, offset).await
    }

    /// List invoice lines of a statement.
    pub async fn statement_lines(&self, statement_id: Uuid) -> EnterpriseResult<Vec<InvoiceLine>> {
        self.store.list_invoice_lines(statement_id).await
    }

    /// Transition a draft statement to issued.
    pub async fn issue_statement(&self, id: Uuid) -> EnterpriseResult<BillingStatement> {
        let mut statement = self.get_statement(id).await?;
        if statement.status != StatementStatus::Draft {
            return Err(EnterpriseError::InvalidInput(format!(
                "only draft statements can be issued (current: {})",
                statement.status.as_str()
            )));
        }
        let now = Utc::now();
        statement.status = StatementStatus::Issued;
        statement.issued_at = Some(now);
        statement.due_at = Some(now + Duration::days(30));
        self.store.update_statement(&statement).await?;
        Ok(statement)
    }

    /// Mark an issued statement as paid.
    pub async fn mark_statement_paid(&self, id: Uuid) -> EnterpriseResult<BillingStatement> {
        let mut statement = self.get_statement(id).await?;
        if statement.status != StatementStatus::Issued {
            return Err(EnterpriseError::InvalidInput(format!(
                "only issued statements can be marked paid (current: {})",
                statement.status.as_str()
            )));
        }
        statement.status = StatementStatus::Paid;
        statement.paid_at = Some(Utc::now());
        self.store.update_statement(&statement).await?;
        Ok(statement)
    }

    /// Void a draft or issued statement.
    pub async fn void_statement(&self, id: Uuid) -> EnterpriseResult<BillingStatement> {
        let mut statement = self.get_statement(id).await?;
        if statement.status != StatementStatus::Draft && statement.status != StatementStatus::Issued
        {
            return Err(EnterpriseError::InvalidInput(format!(
                "only draft or issued statements can be voided (current: {})",
                statement.status.as_str()
            )));
        }
        statement.status = StatementStatus::Void;
        statement.voided_at = Some(Utc::now());
        self.store.update_statement(&statement).await?;
        Ok(statement)
    }

    async fn grant_period_credits(
        &self,
        sub: &Subscription,
        plan: &Plan,
        now: DateTime<Utc>,
    ) -> EnterpriseResult<()> {
        if plan.included_microcredits <= 0 {
            return Ok(());
        }
        let (owner_type, owner_id) = match sub.user_id {
            Some(uid) => (CreditOwnerType::User, uid),
            None => (CreditOwnerType::Tenant, sub.tenant_id),
        };
        let idempotency_key = format!(
            "plan_grant:{}:{}",
            sub.id,
            sub.current_period_start.timestamp()
        );
        self.store
            .apply_credit(&ApplyCreditRequest {
                owner_type,
                owner_id,
                tenant_id: sub.tenant_id,
                amount_microcredits: plan.included_microcredits,
                tx_type: LedgerType::PlanGrant,
                ref_type: Some("subscription".to_string()),
                ref_id: Some(sub.id.to_string()),
                idempotency_key,
                operator_id: Some("billing_service".to_string()),
                note: Some(format!("plan {} period grant", plan.code)),
            })
            .await?;
        let _ = now;
        Ok(())
    }

    async fn fetch_all_transactions(
        &self,
        filter: &TransactionFilter,
    ) -> EnterpriseResult<Vec<mofa_kernel::enterprise::CreditTransaction>> {
        let mut all = Vec::new();
        let mut offset = filter.offset.unwrap_or(0).max(0);
        let page = 1000i64;
        loop {
            let mut page_filter = filter.clone();
            page_filter.limit = Some(page);
            page_filter.offset = Some(offset);
            let batch = self.store.list_transactions(&page_filter).await?;
            let count = batch.len() as i64;
            all.extend(batch);
            if count < page {
                break;
            }
            offset += page;
        }
        Ok(all)
    }
}

fn add_period(start: DateTime<Utc>, period: PlanPeriod) -> EnterpriseResult<DateTime<Utc>> {
    let months = match period {
        PlanPeriod::Monthly => 1,
        PlanPeriod::Yearly => 12,
        _ => 1,
    };
    start
        .checked_add_months(Months::new(months))
        .ok_or_else(|| EnterpriseError::InvalidInput("period overflow".to_string()))
}

fn active_rate(
    rates: &[CreditRate],
    currency: mofa_kernel::enterprise::Currency,
    at: DateTime<Utc>,
) -> Option<CreditRate> {
    rates
        .iter()
        .filter(|rate| rate.currency == currency && rate.is_active_at(at))
        .max_by_key(|rate| rate.effective_from)
        .cloned()
}

/// Convert credits (micro-credits) to fiat minor units with ceiling rounding.
fn credits_to_minor_ceil(credits: i64, microcredits_per_fiat_unit: i64) -> EnterpriseResult<i64> {
    if credits < 0 || microcredits_per_fiat_unit <= 0 {
        return Err(EnterpriseError::InvalidInput(
            "invalid credit conversion input".to_string(),
        ));
    }
    if credits == 0 {
        return Ok(0);
    }
    let numerator = (credits as i128)
        .checked_mul(100)
        .ok_or_else(|| EnterpriseError::InvalidInput("amount overflow".to_string()))?;
    let result =
        (numerator + microcredits_per_fiat_unit as i128 - 1) / microcredits_per_fiat_unit as i128;
    i64::try_from(result)
        .map_err(|_| EnterpriseError::InvalidInput("amount exceeds i64 range".to_string()))
}
