//! Concrete enterprise implementations: PostgreSQL store, domain services and
//! payment channels.

pub mod metering;
pub mod payments;
pub mod postgres;
pub mod services;

pub use metering::{
    CallMeter, DEFAULT_MAX_COMPLETION_TOKENS, EnterpriseBillingConfig, MeteredChatStream,
    MeteredStream, enterprise_error_to_llm_error, estimate_chat_request_prompt_tokens,
    estimate_chat_response_completion_tokens, estimate_completion_tokens, estimate_tokens,
    infer_provider, wrap_chat_stream, wrap_stream,
};
pub use payments::{AlipayChannel, AlipayConfig, WechatPayChannel, WechatPayConfig};
pub use postgres::PostgresEnterpriseStore;
pub use services::{
    BillingService, BudgetService, CreditService, IdentityService, IssuedApiKey, PlanQuotaStatus,
    PricingService, QuotaService, QuotaStatus, QuotaSummary, RechargeCheckout, RechargeService,
    WebhookOutcome,
};

use std::sync::Arc;

use mofa_kernel::enterprise::{EnterpriseStore, PaymentChannel};

/// Convenience bundle holding every enterprise domain service backed by the
/// same [`EnterpriseStore`].
///
/// This is what hosts (the gateway, the SDK and custom applications) wire
/// once at startup and share across request handlers.
#[derive(Clone)]
pub struct EnterpriseServices {
    /// Shared persistence store backing every service.
    pub store: Arc<dyn EnterpriseStore>,
    /// Tenant, user, API key and audit-log service.
    pub identity: IdentityService,
    /// Price rules and credit conversion rates.
    pub pricing: PricingService,
    /// Credit accounts, holds, settlement and ledger.
    pub credits: CreditService,
    /// Persistent budget rules and pre-call checks.
    pub budgets: BudgetService,
    /// Quota reporting for budgets, plans and current-period usage.
    pub quotas: QuotaService,
    /// Plans, subscriptions and billing statements.
    pub billing: BillingService,
    /// Recharge packages, orders, payment callbacks and refunds.
    pub recharge: RechargeService,
}

impl EnterpriseServices {
    /// Build all services on top of a single store.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self {
            store: store.clone(),
            identity: IdentityService::new(store.clone()),
            pricing: PricingService::new(store.clone()),
            credits: CreditService::new(store.clone()),
            budgets: BudgetService::new(store.clone()),
            quotas: QuotaService::new(store.clone()),
            billing: BillingService::new(store.clone()),
            recharge: RechargeService::new(store),
        }
    }

    /// Configure a bootstrap platform-admin API key on the identity service.
    pub fn with_bootstrap_admin_key(mut self, raw_key: impl AsRef<str>) -> Self {
        self.identity = self.identity.with_bootstrap_admin_key(raw_key);
        self
    }

    /// Configure the bootstrap platform-admin key from
    /// `MOFA_BOOTSTRAP_ADMIN_KEY` when set.
    pub fn from_env_bootstrap(mut self) -> Self {
        self.identity = self.identity.from_env_bootstrap();
        self
    }

    /// Register a payment channel implementation.
    pub fn with_channel(mut self, channel: Arc<dyn PaymentChannel>) -> Self {
        self.recharge = self.recharge.with_channel(channel);
        self
    }
}
