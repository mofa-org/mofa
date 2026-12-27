//! Persistent budget rules and pre-call budget checks.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    BudgetCheck, BudgetPeriod, BudgetRule, BudgetScopeType, EnterpriseError, EnterpriseResult,
    EnterpriseStore,
};
use uuid::Uuid;

use super::{start_of_utc_day, start_of_utc_month};

/// Service for persistent per-tenant/user/agent/session budgets.
#[derive(Clone)]
pub struct BudgetService {
    store: Arc<dyn EnterpriseStore>,
}

impl BudgetService {
    /// Create a budget service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self { store }
    }

    /// Create or replace a budget rule (unique by tenant/scope/period).
    pub async fn upsert_budget(&self, rule: &BudgetRule) -> EnterpriseResult<()> {
        if !rule.enabled && rule.max_microcredits.is_none() && rule.max_tokens.is_none() {
            return Err(EnterpriseError::InvalidInput(
                "budget rule requires at least one limit".to_string(),
            ));
        }
        self.store.upsert_budget(rule).await
    }

    /// List budget rules of a tenant.
    pub async fn list_budgets(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<BudgetRule>> {
        self.store.list_budgets(tenant_id).await
    }

    /// Delete a budget rule.
    pub async fn delete_budget(&self, id: Uuid) -> EnterpriseResult<bool> {
        self.store.delete_budget(id).await
    }

    /// Evaluate all enabled budget rules matching the call against recorded
    /// usage, returning `BudgetExceeded` when the projected total would pass a
    /// limit.
    pub async fn check_budget(&self, check: &BudgetCheck) -> EnterpriseResult<()> {
        let rules = self.store.list_budgets(check.tenant_id).await?;
        for rule in rules {
            if !rule.enabled {
                continue;
            }
            let matches = match rule.scope_type {
                BudgetScopeType::Tenant => rule.scope_id == check.tenant_id.to_string(),
                BudgetScopeType::User => {
                    check.user_id.map(|u| u.to_string()).as_deref() == Some(rule.scope_id.as_str())
                }
                BudgetScopeType::Agent => check.agent_id.as_deref() == Some(rule.scope_id.as_str()),
                BudgetScopeType::Session => {
                    check.session_id.as_deref() == Some(rule.scope_id.as_str())
                }
                _ => false,
            };
            if !matches {
                continue;
            }

            let (used_microcredits, used_tokens) =
                usage_for_rule(&self.store, &rule, check.now).await?;

            if let Some(max_microcredits) = rule.max_microcredits {
                let projected = used_microcredits as i128 + check.requested_microcredits as i128;
                if projected > max_microcredits as i128 {
                    return Err(EnterpriseError::BudgetExceeded(format!(
                        "{} {} credit budget exceeded: used {} + requested {} > limit {}",
                        rule.scope_type.as_str(),
                        rule.period.as_str(),
                        used_microcredits,
                        check.requested_microcredits,
                        max_microcredits
                    )));
                }
            }
            if let Some(max_tokens) = rule.max_tokens {
                let projected = used_tokens as i128 + check.requested_tokens as i128;
                if projected > max_tokens as i128 {
                    return Err(EnterpriseError::BudgetExceeded(format!(
                        "{} {} token budget exceeded: used {} + requested {} > limit {}",
                        rule.scope_type.as_str(),
                        rule.period.as_str(),
                        used_tokens,
                        check.requested_tokens,
                        max_tokens
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Resolve usage totals consumed by one budget rule in its current period.
pub(crate) async fn usage_for_rule(
    store: &Arc<dyn EnterpriseStore>,
    rule: &BudgetRule,
    now: DateTime<Utc>,
) -> EnterpriseResult<(i64, i64)> {
    let since: DateTime<Utc> = match rule.period {
        BudgetPeriod::Session => DateTime::UNIX_EPOCH,
        BudgetPeriod::Daily => start_of_utc_day(now),
        BudgetPeriod::Monthly => start_of_utc_month(now),
        _ => return Ok((0, 0)),
    };
    match rule.scope_type {
        BudgetScopeType::Tenant => {
            store
                .usage_totals_since(Some(rule.tenant_id), None, None, None, since)
                .await
        }
        BudgetScopeType::User => {
            let user_id = Uuid::parse_str(&rule.scope_id).map_err(|_| {
                EnterpriseError::InvalidInput(format!(
                    "budget rule {} has invalid user scope_id '{}'",
                    rule.id, rule.scope_id
                ))
            })?;
            store
                .usage_totals_since(Some(rule.tenant_id), Some(user_id), None, None, since)
                .await
        }
        BudgetScopeType::Agent => {
            store
                .usage_totals_since(
                    Some(rule.tenant_id),
                    None,
                    Some(rule.scope_id.clone()),
                    None,
                    since,
                )
                .await
        }
        BudgetScopeType::Session => {
            store
                .usage_totals_since(
                    Some(rule.tenant_id),
                    None,
                    None,
                    Some(rule.scope_id.clone()),
                    since,
                )
                .await
        }
        _ => Ok((0, 0)),
    }
}
