//! Quota reporting for budgets, subscriptions and current-period usage.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    BudgetPeriod, BudgetRule, BudgetScopeType, EnterpriseResult, EnterpriseStore, Plan,
    Subscription, UsageFilter, UsageSummary,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::{budget::usage_for_rule, start_of_utc_month};

/// Current usage against one persistent budget rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaStatus {
    /// Budget rule ID.
    pub rule_id: Uuid,
    /// Budget scope type.
    pub scope_type: BudgetScopeType,
    /// Budget scope identifier.
    pub scope_id: String,
    /// Budget period.
    pub period: BudgetPeriod,
    /// Maximum micro-credits in the period.
    pub max_microcredits: Option<i64>,
    /// Consumed micro-credits in the period.
    pub used_microcredits: i64,
    /// Remaining micro-credits, if a limit is configured.
    pub remaining_microcredits: Option<i64>,
    /// Whether the credit limit has been reached.
    pub microcredits_exceeded: bool,
    /// Maximum tokens in the period.
    pub max_tokens: Option<u64>,
    /// Consumed tokens in the period.
    pub used_tokens: i64,
    /// Remaining tokens, if a limit is configured.
    pub remaining_tokens: Option<i64>,
    /// Whether the token limit has been reached.
    pub tokens_exceeded: bool,
}

impl QuotaStatus {
    fn from_rule(rule: &BudgetRule, used_microcredits: i64, used_tokens: i64) -> Self {
        let remaining_microcredits = rule
            .max_microcredits
            .map(|limit| (limit - used_microcredits).max(0));
        let remaining_tokens = rule
            .max_tokens
            .map(|limit| (i64::try_from(limit).unwrap_or(i64::MAX) - used_tokens).max(0));
        Self {
            rule_id: rule.id,
            scope_type: rule.scope_type,
            scope_id: rule.scope_id.clone(),
            period: rule.period,
            max_microcredits: rule.max_microcredits,
            used_microcredits,
            remaining_microcredits,
            microcredits_exceeded: rule
                .max_microcredits
                .map(|limit| used_microcredits >= limit)
                .unwrap_or(false),
            max_tokens: rule.max_tokens,
            used_tokens,
            remaining_tokens,
            tokens_exceeded: rule
                .max_tokens
                .map(|limit| used_tokens >= i64::try_from(limit).unwrap_or(i64::MAX))
                .unwrap_or(false),
        }
    }
}

/// Subscription plan limits shown alongside budget quotas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanQuotaStatus {
    /// Subscription ID.
    pub subscription_id: Uuid,
    /// Plan ID.
    pub plan_id: Uuid,
    /// Plan code.
    pub plan_code: String,
    /// Plan display name.
    pub plan_name: String,
    /// Credits included per period.
    pub included_microcredits: i64,
    /// Whether overage is allowed.
    pub overage_allowed: bool,
    /// Optional plan-specific quota limits JSON.
    pub quota_limits: Option<Value>,
    /// Current subscription period start.
    pub current_period_start: DateTime<Utc>,
    /// Current subscription period end.
    pub current_period_end: DateTime<Utc>,
}

impl PlanQuotaStatus {
    fn from_subscription(subscription: &Subscription, plan: &Plan) -> Self {
        Self {
            subscription_id: subscription.id,
            plan_id: plan.id,
            plan_code: plan.code.clone(),
            plan_name: plan.name.clone(),
            included_microcredits: plan.included_microcredits,
            overage_allowed: plan.overage_allowed,
            quota_limits: plan.quota_limits.clone(),
            current_period_start: subscription.current_period_start,
            current_period_end: subscription.current_period_end,
        }
    }
}

/// Aggregated quota view for one tenant.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaSummary {
    /// Tenant the summary belongs to.
    pub tenant_id: Uuid,
    /// Time the summary was computed.
    pub generated_at: DateTime<Utc>,
    /// Usage summary for the current calendar month.
    pub usage: UsageSummary,
    /// Active tenant-level plan, when one exists.
    pub plan: Option<PlanQuotaStatus>,
    /// Persistent budget rules with their current consumption.
    pub quotas: Vec<QuotaStatus>,
}

/// Service exposing budget/subscription quota status.
#[derive(Clone)]
pub struct QuotaService {
    store: Arc<dyn EnterpriseStore>,
}

impl QuotaService {
    /// Create a quota service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self { store }
    }

    /// Compute quota status for a tenant at `now`.
    pub async fn summary(
        &self,
        tenant_id: Uuid,
        now: DateTime<Utc>,
    ) -> EnterpriseResult<QuotaSummary> {
        let rules = self.store.list_budgets(tenant_id).await?;
        let mut quotas = Vec::with_capacity(rules.len());
        for rule in &rules {
            let (used_microcredits, used_tokens) = usage_for_rule(&self.store, rule, now).await?;
            quotas.push(QuotaStatus::from_rule(rule, used_microcredits, used_tokens));
        }

        let subscription = self.store.get_active_subscription(tenant_id, None).await?;
        let plan = match subscription {
            Some(subscription) => {
                let plan = self.store.get_plan(subscription.plan_id).await?;
                plan.map(|plan| PlanQuotaStatus::from_subscription(&subscription, &plan))
            }
            None => None,
        };

        let usage = self
            .store
            .summarize_usage(&UsageFilter {
                tenant_id: Some(tenant_id),
                from: Some(start_of_utc_month(now)),
                ..Default::default()
            })
            .await?;

        Ok(QuotaSummary {
            tenant_id,
            generated_at: now,
            usage,
            plan,
            quotas,
        })
    }

    /// Return only the budget rules whose limits are currently exhausted.
    pub async fn exceeded(
        &self,
        tenant_id: Uuid,
        now: DateTime<Utc>,
    ) -> EnterpriseResult<Vec<QuotaStatus>> {
        Ok(self
            .summary(tenant_id, now)
            .await?
            .quotas
            .into_iter()
            .filter(|quota| quota.microcredits_exceeded || quota.tokens_exceeded)
            .collect())
    }
}
