//! Persistence contracts for the enterprise identity, billing and payment domain.
//!
//! The traits live in the microkernel; implementations live in
//! `mofa-foundation` (PostgreSQL first). [`EnterpriseStore`] is a marker
//! supertrait automatically implemented for any backend providing every
//! domain store.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::error::EnterpriseResult;
use super::money::Currency;
use super::types::*;

/// Tenant, user, API key and audit-log persistence.
#[async_trait]
pub trait IdentityStore: Send + Sync {
    /// Insert a tenant.
    async fn create_tenant(&self, tenant: &Tenant) -> EnterpriseResult<()>;
    /// Fetch a tenant by ID.
    async fn get_tenant(&self, id: Uuid) -> EnterpriseResult<Option<Tenant>>;
    /// Fetch a tenant by slug.
    async fn get_tenant_by_slug(&self, slug: &str) -> EnterpriseResult<Option<Tenant>>;
    /// List all tenants.
    async fn list_tenants(&self) -> EnterpriseResult<Vec<Tenant>>;
    /// Update a tenant.
    async fn update_tenant(&self, tenant: &Tenant) -> EnterpriseResult<()>;

    /// Insert a user.
    async fn create_user(&self, user: &UserAccount) -> EnterpriseResult<()>;
    /// Fetch a user by ID.
    async fn get_user(&self, id: Uuid) -> EnterpriseResult<Option<UserAccount>>;
    /// Fetch a user by tenant and email.
    async fn get_user_by_email(
        &self,
        tenant_id: Uuid,
        email: &str,
    ) -> EnterpriseResult<Option<UserAccount>>;
    /// List users of a tenant.
    async fn list_users(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<UserAccount>>;
    /// Update a user.
    async fn update_user(&self, user: &UserAccount) -> EnterpriseResult<()>;

    /// Insert an API key record.
    async fn create_api_key(&self, key: &ApiKey) -> EnterpriseResult<()>;
    /// Look up an API key by prefix.
    async fn get_api_key_by_prefix(&self, prefix: &str) -> EnterpriseResult<Option<ApiKey>>;
    /// Look up an API key by ID.
    async fn get_api_key(&self, id: Uuid) -> EnterpriseResult<Option<ApiKey>>;
    /// List API keys of a tenant.
    async fn list_api_keys(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<ApiKey>>;
    /// Update an API key record.
    async fn update_api_key(&self, key: &ApiKey) -> EnterpriseResult<()>;
    /// Update last-used timestamp.
    async fn touch_api_key(&self, id: Uuid, at: DateTime<Utc>) -> EnterpriseResult<()>;

    /// Append an audit log entry.
    async fn append_audit_log(&self, log: &AuditLog) -> EnterpriseResult<()>;
    /// List audit logs, optionally scoped to a tenant.
    async fn list_audit_logs(
        &self,
        tenant_id: Option<Uuid>,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<AuditLog>>;
}

/// Model price rules and credit conversion rates.
#[async_trait]
pub trait PricingStore: Send + Sync {
    /// Insert a price rule.
    async fn create_price_rule(&self, rule: &PriceRule) -> EnterpriseResult<()>;
    /// Update a price rule.
    async fn update_price_rule(&self, rule: &PriceRule) -> EnterpriseResult<()>;
    /// Delete a price rule.
    async fn delete_price_rule(&self, id: Uuid) -> EnterpriseResult<bool>;
    /// Fetch a price rule by ID.
    async fn get_price_rule(&self, id: Uuid) -> EnterpriseResult<Option<PriceRule>>;
    /// List price rules visible to a tenant (platform defaults + tenant overrides),
    /// or only platform defaults when `tenant_id` is `None`.
    async fn list_price_rules(&self, tenant_id: Option<Uuid>) -> EnterpriseResult<Vec<PriceRule>>;
    /// Insert a credit conversion rate.
    async fn create_credit_rate(&self, rate: &CreditRate) -> EnterpriseResult<()>;
    /// List credit rates, optionally filtered by currency.
    async fn list_credit_rates(
        &self,
        currency: Option<Currency>,
    ) -> EnterpriseResult<Vec<CreditRate>>;
}

/// Credit accounts, holds, ledger transactions and credit application.
#[async_trait]
pub trait CreditStore: Send + Sync {
    /// Ensure a credit account exists and return it.
    async fn ensure_credit_account(
        &self,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
        tenant_id: Uuid,
    ) -> EnterpriseResult<CreditAccount>;
    /// Fetch a credit account.
    async fn get_credit_account(
        &self,
        owner_type: CreditOwnerType,
        owner_id: Uuid,
    ) -> EnterpriseResult<Option<CreditAccount>>;

    /// Place a hold on the first candidate account with sufficient available balance.
    async fn create_hold(&self, request: &HoldRequest) -> EnterpriseResult<CreditHold>;
    /// Fetch a hold by ID.
    async fn get_hold(&self, id: Uuid) -> EnterpriseResult<Option<CreditHold>>;
    /// Fetch a hold by request ID.
    async fn get_hold_by_request_id(
        &self,
        request_id: &str,
    ) -> EnterpriseResult<Option<CreditHold>>;
    /// Settle a hold atomically with usage persistence and ledger entry.
    async fn settle_hold(&self, request: &SettleRequest) -> EnterpriseResult<CreditTransaction>;
    /// Release a held reservation without charging.
    async fn release_hold(
        &self,
        hold_id: Uuid,
        reason: &str,
    ) -> EnterpriseResult<Option<CreditHold>>;
    /// Expire stale held reservations and release their funds.
    async fn expire_holds(&self, now: DateTime<Utc>) -> EnterpriseResult<u64>;
    /// Apply a non-usage credit change (grant/topup/refund/adjust) idempotently.
    async fn apply_credit(
        &self,
        request: &ApplyCreditRequest,
    ) -> EnterpriseResult<CreditTransaction>;
    /// Look up a ledger entry by idempotency key.
    async fn get_transaction_by_idempotency_key(
        &self,
        key: &str,
    ) -> EnterpriseResult<Option<CreditTransaction>>;
    /// List ledger entries matching the filter.
    async fn list_transactions(
        &self,
        filter: &TransactionFilter,
    ) -> EnterpriseResult<Vec<CreditTransaction>>;
}

/// Usage ledger and persistent budgets.
#[async_trait]
pub trait UsageStore: Send + Sync {
    /// Insert a usage record (idempotent by request_id).
    async fn insert_usage(&self, usage: &UsageRecord) -> EnterpriseResult<()>;
    /// List usage records matching the filter.
    async fn list_usage(&self, filter: &UsageFilter) -> EnterpriseResult<Vec<UsageRecord>>;
    /// Summarize usage records matching the filter.
    async fn summarize_usage(&self, filter: &UsageFilter) -> EnterpriseResult<UsageSummary>;
    /// Grouped usage report.
    async fn usage_by_group(
        &self,
        filter: &UsageFilter,
        group_by: UsageGroupBy,
    ) -> EnterpriseResult<Vec<UsageGroupRow>>;
    /// Sum consumed micro-credits and tokens since `since`.
    async fn usage_totals_since(
        &self,
        tenant_id: Option<Uuid>,
        user_id: Option<Uuid>,
        agent_id: Option<String>,
        session_id: Option<String>,
        since: DateTime<Utc>,
    ) -> EnterpriseResult<(i64, i64)>;

    /// Create or update a budget rule (unique by tenant/scope/period).
    async fn upsert_budget(&self, rule: &BudgetRule) -> EnterpriseResult<()>;
    /// List budget rules of a tenant.
    async fn list_budgets(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<BudgetRule>>;
    /// Delete a budget rule.
    async fn delete_budget(&self, id: Uuid) -> EnterpriseResult<bool>;
}

/// Plans, subscriptions, statements and invoice lines.
#[async_trait]
pub trait BillingStore: Send + Sync {
    /// Insert a plan.
    async fn create_plan(&self, plan: &Plan) -> EnterpriseResult<()>;
    /// Fetch a plan by ID.
    async fn get_plan(&self, id: Uuid) -> EnterpriseResult<Option<Plan>>;
    /// Fetch a plan by code.
    async fn get_plan_by_code(&self, code: &str) -> EnterpriseResult<Option<Plan>>;
    /// List plans.
    async fn list_plans(&self) -> EnterpriseResult<Vec<Plan>>;
    /// Update a plan.
    async fn update_plan(&self, plan: &Plan) -> EnterpriseResult<()>;

    /// Insert a subscription.
    async fn create_subscription(&self, sub: &Subscription) -> EnterpriseResult<()>;
    /// Fetch a subscription by ID.
    async fn get_subscription(&self, id: Uuid) -> EnterpriseResult<Option<Subscription>>;
    /// Fetch the active subscription of a tenant/user.
    async fn get_active_subscription(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
    ) -> EnterpriseResult<Option<Subscription>>;
    /// List subscriptions of a tenant.
    async fn list_subscriptions(&self, tenant_id: Uuid) -> EnterpriseResult<Vec<Subscription>>;
    /// Update a subscription.
    async fn update_subscription(&self, sub: &Subscription) -> EnterpriseResult<()>;

    /// Insert a statement.
    async fn create_statement(&self, statement: &BillingStatement) -> EnterpriseResult<()>;
    /// Fetch a statement by ID.
    async fn get_statement(&self, id: Uuid) -> EnterpriseResult<Option<BillingStatement>>;
    /// Fetch a statement by number.
    async fn get_statement_by_no(
        &self,
        statement_no: &str,
    ) -> EnterpriseResult<Option<BillingStatement>>;
    /// List statements of a tenant.
    async fn list_statements(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<BillingStatement>>;
    /// Update a statement.
    async fn update_statement(&self, statement: &BillingStatement) -> EnterpriseResult<()>;
    /// Add a line item to a statement.
    async fn add_invoice_line(&self, line: &InvoiceLine) -> EnterpriseResult<()>;
    /// List line items of a statement.
    async fn list_invoice_lines(&self, statement_id: Uuid) -> EnterpriseResult<Vec<InvoiceLine>>;
}

/// Credit packages, recharge orders, payments, refunds and channel settings.
#[async_trait]
pub trait PaymentStore: Send + Sync {
    /// Insert a credit package.
    async fn create_credit_package(&self, package: &CreditPackage) -> EnterpriseResult<()>;
    /// Fetch a credit package by ID.
    async fn get_credit_package(&self, id: Uuid) -> EnterpriseResult<Option<CreditPackage>>;
    /// List credit packages.
    async fn list_credit_packages(
        &self,
        enabled_only: bool,
    ) -> EnterpriseResult<Vec<CreditPackage>>;
    /// Update a credit package.
    async fn update_credit_package(&self, package: &CreditPackage) -> EnterpriseResult<()>;

    /// Insert a recharge order.
    async fn create_recharge_order(&self, order: &RechargeOrder) -> EnterpriseResult<()>;
    /// Fetch a recharge order by order number.
    async fn get_recharge_order_by_no(
        &self,
        order_no: &str,
    ) -> EnterpriseResult<Option<RechargeOrder>>;
    /// Fetch a recharge order by idempotency key.
    async fn get_recharge_order_by_idempotency_key(
        &self,
        key: &str,
    ) -> EnterpriseResult<Option<RechargeOrder>>;
    /// List orders of a tenant.
    async fn list_recharge_orders(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<RechargeOrder>>;
    /// Update a recharge order.
    async fn update_recharge_order(&self, order: &RechargeOrder) -> EnterpriseResult<()>;

    /// Record a payment transaction. Returns `false` when the channel transaction
    /// ID already exists (replay).
    async fn record_payment_transaction(&self, tx: &PaymentTransaction) -> EnterpriseResult<bool>;
    /// Record a webhook event for replay protection. Returns `false` if already seen.
    async fn record_webhook_event(&self, event: &PaymentWebhookEvent) -> EnterpriseResult<bool>;
    /// Mark a webhook event processed.
    async fn mark_webhook_processed(&self, id: Uuid, at: DateTime<Utc>) -> EnterpriseResult<()>;
    /// Insert a refund record.
    async fn create_refund(&self, refund: &PaymentRefund) -> EnterpriseResult<()>;
    /// Fetch a refund by ID.
    async fn get_refund(&self, id: Uuid) -> EnterpriseResult<Option<PaymentRefund>>;
    /// Fetch a refund by refund number.
    async fn get_refund_by_no(&self, refund_no: &str) -> EnterpriseResult<Option<PaymentRefund>>;
    /// List refunds of an order.
    async fn list_refunds(&self, order_id: Uuid) -> EnterpriseResult<Vec<PaymentRefund>>;
    /// Update a refund record.
    async fn update_refund(&self, refund: &PaymentRefund) -> EnterpriseResult<()>;
    /// Upsert a payment channel setting.
    async fn upsert_payment_channel_setting(
        &self,
        setting: &PaymentChannelSetting,
    ) -> EnterpriseResult<()>;
    /// List payment channel settings.
    async fn list_payment_channel_settings(&self) -> EnterpriseResult<Vec<PaymentChannelSetting>>;
}

/// Aggregate store contract used by enterprise services.
///
/// Automatically implemented for any backend that provides every domain
/// store trait.
pub trait EnterpriseStore:
    IdentityStore + PricingStore + CreditStore + UsageStore + BillingStore + PaymentStore + Send + Sync
{
}

impl<T> EnterpriseStore for T where
    T: IdentityStore
        + PricingStore
        + CreditStore
        + UsageStore
        + BillingStore
        + PaymentStore
        + Send
        + Sync
{
}
