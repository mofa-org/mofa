//! Database-backed pricing resolution and price management.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    CreditRate, Currency, EnterpriseError, EnterpriseResult, EnterpriseStore, PriceRule,
    ResolvedPrice, model_pattern_matches,
};
use uuid::Uuid;

/// Pricing service: manages price rules/credit rates and resolves the active
/// price for a tenant call.
#[derive(Clone)]
pub struct PricingService {
    store: Arc<dyn EnterpriseStore>,
}

impl PricingService {
    /// Create a pricing service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self { store }
    }

    /// Insert a price rule.
    pub async fn create_price_rule(&self, rule: PriceRule) -> EnterpriseResult<PriceRule> {
        self.store.create_price_rule(&rule).await?;
        Ok(rule)
    }

    /// Update a price rule.
    pub async fn update_price_rule(&self, rule: &PriceRule) -> EnterpriseResult<()> {
        self.store.update_price_rule(rule).await
    }

    /// Fetch a price rule.
    pub async fn get_price_rule(&self, id: Uuid) -> EnterpriseResult<Option<PriceRule>> {
        self.store.get_price_rule(id).await
    }

    /// List price rules visible to a tenant (platform defaults plus overrides).
    pub async fn list_price_rules(
        &self,
        tenant_id: Option<Uuid>,
    ) -> EnterpriseResult<Vec<PriceRule>> {
        self.store.list_price_rules(tenant_id).await
    }

    /// Delete a price rule.
    pub async fn delete_price_rule(&self, id: Uuid) -> EnterpriseResult<bool> {
        self.store.delete_price_rule(id).await
    }

    /// Insert a credit conversion rate.
    pub async fn create_credit_rate(
        &self,
        currency: Currency,
        microcredits_per_fiat_unit: i64,
    ) -> EnterpriseResult<CreditRate> {
        let rate = CreditRate::new(currency, microcredits_per_fiat_unit)?;
        self.store.create_credit_rate(&rate).await?;
        Ok(rate)
    }

    /// List credit rates, optionally filtered by currency.
    pub async fn list_credit_rates(
        &self,
        currency: Option<Currency>,
    ) -> EnterpriseResult<Vec<CreditRate>> {
        self.store.list_credit_rates(currency).await
    }

    /// Resolve the active credit conversion rate for a currency at `now`.
    pub async fn resolve_credit_rate(
        &self,
        currency: Currency,
        now: DateTime<Utc>,
    ) -> EnterpriseResult<i64> {
        let mut rates = self.store.list_credit_rates(Some(currency)).await?;
        rates.retain(|rate| rate.is_active_at(now));
        rates.sort_by_key(|rate| rate.effective_from);
        rates
            .last()
            .map(|rate| rate.microcredits_per_fiat_unit)
            .ok_or(EnterpriseError::PriceNotFound {
                provider: "credit-rate".to_string(),
                model: "rate".to_string(),
                currency,
            })
    }

    /// Resolve the price for `provider`/`model` under the tenant's billing
    /// currency at `now`.
    ///
    /// Precedence: tenant override > platform default, exact model > wildcard,
    /// longer prefix > shorter prefix, newer `effective_from` > older.
    pub async fn resolve_price(
        &self,
        tenant_id: Uuid,
        provider: &str,
        model: &str,
        now: DateTime<Utc>,
    ) -> EnterpriseResult<ResolvedPrice> {
        let tenant = self
            .store
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {tenant_id}")))?;
        let currency = tenant.billing_currency;

        let rules = self.store.list_price_rules(Some(tenant_id)).await?;
        let mut candidates: Vec<PriceRule> = rules
            .into_iter()
            .filter(|rule| {
                rule.currency == currency
                    && rule.enabled
                    && rule.is_active_at(now)
                    && rule.provider.eq_ignore_ascii_case(provider)
                    && model_pattern_matches(&rule.model_pattern, model)
            })
            .collect();

        candidates.sort_by_key(|rule| {
            let tenant_specific = rule.tenant_id.is_some();
            let exact = !rule.model_pattern.contains('*');
            let prefix_len = rule.model_pattern.trim_end_matches('*').len();
            (tenant_specific, exact, prefix_len, rule.effective_from)
        });

        let Some(rule) = candidates.pop() else {
            return Err(EnterpriseError::PriceNotFound {
                provider: provider.to_string(),
                model: model.to_string(),
                currency,
            });
        };

        let rate = self.resolve_credit_rate(currency, now).await?;
        Ok(ResolvedPrice {
            price_id: rule.id,
            provider: rule.provider,
            model: model.to_string(),
            currency,
            input_price_micros_per_1k: rule.input_price_micros_per_1k,
            output_price_micros_per_1k: rule.output_price_micros_per_1k,
            cached_input_price_micros_per_1k: rule.cached_input_price_micros_per_1k,
            microcredits_per_fiat_unit: rate,
        })
    }
}
