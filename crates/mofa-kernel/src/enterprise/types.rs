//! Core data types for MoFA's enterprise identity, metering, credits and
//! billing capabilities.
//!
//! These are plain serializable types with no storage or crypto
//! dependencies. Concrete persistence lives in `mofa-foundation`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use super::error::{EnterpriseError, EnterpriseResult};
use super::money::Currency;

// ─────────────────────────────────────────────────────────────────────────────
// Identity
// ─────────────────────────────────────────────────────────────────────────────

/// Lifecycle status of a tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TenantStatus {
    /// Tenant is active and can consume services.
    #[default]
    Active,
    /// Tenant is suspended and all credentials are rejected.
    Suspended,
}

/// Controls which credit accounts are charged for a tenant's calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BillingMode {
    /// Charge only the calling user's account.
    UserPrepaid,
    /// Charge the user's account first, then fall back to the tenant pool.
    #[default]
    UserThenTenant,
    /// Charge only the tenant pool regardless of the calling user.
    TenantPool,
}

impl TenantStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Suspended => "suspended",
        }
    }
}

impl BillingMode {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserPrepaid => "user_prepaid",
            Self::UserThenTenant => "user_then_tenant",
            Self::TenantPool => "tenant_pool",
        }
    }
}

impl UserStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
        }
    }
}

impl UserRole {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PlatformAdmin => "platform_admin",
            Self::TenantAdmin => "tenant_admin",
            Self::Member => "member",
        }
    }
}

impl ApiKeyStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Revoked => "revoked",
            Self::Expired => "expired",
        }
    }
}

/// A tenant (customer organization).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tenant {
    /// Unique tenant ID.
    pub id: Uuid,
    /// Human readable name.
    pub name: String,
    /// URL-safe unique slug.
    pub slug: String,
    /// Lifecycle status.
    pub status: TenantStatus,
    /// Currency used for pricing the tenant's calls and statements.
    pub billing_currency: Currency,
    /// Which accounts are charged for calls.
    pub billing_mode: BillingMode,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl Tenant {
    /// Create a new active tenant with validation.
    pub fn new(
        name: impl Into<String>,
        slug: impl Into<String>,
        billing_currency: Currency,
    ) -> EnterpriseResult<Self> {
        let name = name.into();
        let slug = slug.into();
        if name.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "tenant name must not be empty".to_string(),
            ));
        }
        if slug.trim().is_empty()
            || !slug
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        {
            return Err(EnterpriseError::InvalidInput(
                "tenant slug must contain lowercase ASCII letters, digits and hyphens".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            name,
            slug,
            status: TenantStatus::Active,
            billing_currency,
            billing_mode: BillingMode::default(),
            created_at: now,
            updated_at: now,
        })
    }
}

/// Lifecycle status of a user account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UserStatus {
    /// User can authenticate and consume services.
    #[default]
    Active,
    /// User credentials are rejected.
    Disabled,
}

/// Coarse role of a user within a tenant (or platform).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UserRole {
    /// Platform operator with cross-tenant access.
    PlatformAdmin,
    /// Tenant administrator.
    TenantAdmin,
    /// Regular member.
    #[default]
    Member,
}

/// A user account belonging to a tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserAccount {
    /// Unique user ID.
    pub id: Uuid,
    /// Owning tenant ID.
    pub tenant_id: Uuid,
    /// Login email (unique per tenant).
    pub email: String,
    /// Display name.
    pub display_name: String,
    /// Role of the user.
    pub role: UserRole,
    /// Lifecycle status.
    pub status: UserStatus,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl UserAccount {
    /// Create a new active user with validation.
    pub fn new(
        tenant_id: Uuid,
        email: impl Into<String>,
        display_name: impl Into<String>,
        role: UserRole,
    ) -> EnterpriseResult<Self> {
        let email = email.into().trim().to_lowercase();
        if !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
            return Err(EnterpriseError::InvalidInput(
                "email must be a valid address".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            tenant_id,
            email,
            display_name: display_name.into(),
            role,
            status: UserStatus::Active,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Lifecycle status of an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApiKeyStatus {
    /// Key is usable.
    #[default]
    Active,
    /// Key has been revoked by an administrator.
    Revoked,
    /// Key is past its expiry timestamp.
    Expired,
}

/// An API key record. The plaintext secret is never stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiKey {
    /// Unique key record ID.
    pub id: Uuid,
    /// Owning tenant ID.
    pub tenant_id: Uuid,
    /// Optional owning user ID. `None` means a tenant-scoped key.
    pub user_id: Option<Uuid>,
    /// Human readable label.
    pub name: String,
    /// Public lookup prefix embedded in the key string.
    pub key_prefix: String,
    /// Hash of the full secret.
    pub key_hash: String,
    /// Granted scopes.
    pub scopes: Vec<String>,
    /// Lifecycle status.
    pub status: ApiKeyStatus,
    /// Optional expiry timestamp.
    pub expires_at: Option<DateTime<Utc>>,
    /// Last time the key authenticated a request.
    pub last_used_at: Option<DateTime<Utc>>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Revocation timestamp.
    pub revoked_at: Option<DateTime<Utc>>,
}

/// Verified identity attached to every authenticated gateway request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantContext {
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// User ID when the key belongs to a user.
    pub user_id: Option<Uuid>,
    /// API key ID used for authentication.
    pub api_key_id: Option<Uuid>,
    /// Roles inherited from the key owner.
    pub roles: Vec<UserRole>,
    /// Scopes granted to the key.
    pub scopes: Vec<String>,
    /// Whether the caller is a platform administrator.
    pub is_platform_admin: bool,
}

impl TenantContext {
    /// Check whether a scope is granted. Platform admins bypass scope checks.
    pub fn has_scope(&self, scope: &str) -> bool {
        self.is_platform_admin || self.scopes.iter().any(|s| s == scope)
    }

    /// Require a scope, returning a forbidden error if missing.
    pub fn require_scope(&self, scope: &str) -> EnterpriseResult<()> {
        if self.has_scope(scope) {
            Ok(())
        } else {
            Err(EnterpriseError::Forbidden(format!(
                "missing required scope: {scope}"
            )))
        }
    }
}

/// Audit trail entry for administrative and billing actions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AuditLog {
    /// Sequential log ID (ignored on insert).
    pub id: i64,
    /// Tenant scope, if any.
    pub tenant_id: Option<Uuid>,
    /// Actor type (platform_admin, tenant_admin, user, api_key, system).
    pub actor_type: String,
    /// Actor ID, if available.
    pub actor_id: Option<Uuid>,
    /// Action name (e.g. `api_key.create`).
    pub action: String,
    /// Resource type (e.g. `api_key`).
    pub resource_type: String,
    /// Resource identifier.
    pub resource_id: String,
    /// Optional request correlation ID.
    pub request_id: Option<String>,
    /// Optional client IP.
    pub ip: Option<String>,
    /// Free-form details.
    pub detail: Option<Value>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Pricing
// ─────────────────────────────────────────────────────────────────────────────

/// Per-model token price rule, expressed in fiat micro-units per 1k tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PriceRule {
    /// Unique rule ID.
    pub id: Uuid,
    /// Tenant override scope. `None` means platform default.
    pub tenant_id: Option<Uuid>,
    /// Provider name (e.g. `openai`).
    pub provider: String,
    /// Exact model name or a `prefix*` wildcard pattern.
    pub model_pattern: String,
    /// Currency of the listed prices.
    pub currency: Currency,
    /// Input price in fiat micro-units per 1k tokens.
    pub input_price_micros_per_1k: i64,
    /// Output price in fiat micro-units per 1k tokens.
    pub output_price_micros_per_1k: i64,
    /// Cached input price in fiat micro-units per 1k tokens (optional, 0 if unused).
    pub cached_input_price_micros_per_1k: i64,
    /// Effective start.
    pub effective_from: DateTime<Utc>,
    /// Effective end (exclusive). `None` means open-ended.
    pub effective_to: Option<DateTime<Utc>>,
    /// Whether this rule is active.
    pub enabled: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl PriceRule {
    /// Create a validated price rule effective from `now`.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tenant_id: Option<Uuid>,
        provider: impl Into<String>,
        model_pattern: impl Into<String>,
        currency: Currency,
        input_price_micros_per_1k: i64,
        output_price_micros_per_1k: i64,
        cached_input_price_micros_per_1k: i64,
    ) -> EnterpriseResult<Self> {
        let provider = provider.into();
        let model_pattern = model_pattern.into();
        if provider.trim().is_empty() || model_pattern.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "provider and model pattern must not be empty".to_string(),
            ));
        }
        if input_price_micros_per_1k < 0
            || output_price_micros_per_1k < 0
            || cached_input_price_micros_per_1k < 0
        {
            return Err(EnterpriseError::InvalidInput(
                "prices must be non-negative".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            tenant_id,
            provider: provider.to_lowercase(),
            model_pattern,
            currency,
            input_price_micros_per_1k,
            output_price_micros_per_1k,
            cached_input_price_micros_per_1k,
            effective_from: now,
            effective_to: None,
            enabled: true,
            created_at: now,
            updated_at: now,
        })
    }

    /// Whether this rule is active at `now`.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.enabled
            && self.effective_from <= now
            && self.effective_to.map(|end| now < end).unwrap_or(true)
    }
}

/// Match a model name against a price rule pattern (`*` matches any suffix).
pub fn model_pattern_matches(pattern: &str, model: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let model = model.to_lowercase();
    if pattern == "*" {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix('*') {
        model.starts_with(prefix)
    } else {
        pattern == model
    }
}

/// Conversion rate from one fiat currency unit to micro-credits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditRate {
    /// Unique rate ID.
    pub id: Uuid,
    /// Currency the rate applies to.
    pub currency: Currency,
    /// Micro-credits granted per 1 unit of fiat currency.
    pub microcredits_per_fiat_unit: i64,
    /// Effective start.
    pub effective_from: DateTime<Utc>,
    /// Effective end (exclusive).
    pub effective_to: Option<DateTime<Utc>>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl CreditRate {
    /// Create a validated credit rate effective from `now`.
    pub fn new(currency: Currency, microcredits_per_fiat_unit: i64) -> EnterpriseResult<Self> {
        if microcredits_per_fiat_unit <= 0 {
            return Err(EnterpriseError::InvalidInput(
                "microcredits_per_fiat_unit must be positive".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            currency,
            microcredits_per_fiat_unit,
            effective_from: now,
            effective_to: None,
            created_at: now,
            updated_at: now,
        })
    }

    /// Whether this rate is active at `now`.
    pub fn is_active_at(&self, now: DateTime<Utc>) -> bool {
        self.effective_from <= now && self.effective_to.map(|end| now < end).unwrap_or(true)
    }
}

/// Price resolved for one call, including the credit conversion snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedPrice {
    /// Chosen price rule ID.
    pub price_id: Uuid,
    /// Provider name.
    pub provider: String,
    /// Concrete model name.
    pub model: String,
    /// Listing currency.
    pub currency: Currency,
    /// Input price in fiat micro-units per 1k tokens.
    pub input_price_micros_per_1k: i64,
    /// Output price in fiat micro-units per 1k tokens.
    pub output_price_micros_per_1k: i64,
    /// Cached input price in fiat micro-units per 1k tokens.
    pub cached_input_price_micros_per_1k: i64,
    /// Credit conversion rate snapshot.
    pub microcredits_per_fiat_unit: i64,
}

impl ResolvedPrice {
    /// Estimate the reservation upper bound for a call.
    pub fn estimate_hold(
        &self,
        prompt_tokens: u32,
        max_completion_tokens: u32,
    ) -> EnterpriseResult<super::money::CreditCost> {
        super::money::calculate_credit_cost(
            prompt_tokens,
            max_completion_tokens,
            self.input_price_micros_per_1k,
            self.output_price_micros_per_1k,
            self.microcredits_per_fiat_unit,
        )
    }

    /// Compute actual cost from provider-returned token usage.
    pub fn actual_cost(
        &self,
        prompt_tokens: u32,
        completion_tokens: u32,
    ) -> EnterpriseResult<super::money::CreditCost> {
        super::money::calculate_credit_cost(
            prompt_tokens,
            completion_tokens,
            self.input_price_micros_per_1k,
            self.output_price_micros_per_1k,
            self.microcredits_per_fiat_unit,
        )
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Credits
// ─────────────────────────────────────────────────────────────────────────────

/// Owner type of a credit account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CreditOwnerType {
    /// Tenant-wide pool.
    Tenant,
    /// Individual end-user account.
    User,
}

impl CreditOwnerType {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::User => "user",
        }
    }
}

/// A credits balance account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditAccount {
    /// Account ID.
    pub id: Uuid,
    /// Owner type.
    pub owner_type: CreditOwnerType,
    /// Owner ID (tenant ID or user ID).
    pub owner_id: Uuid,
    /// Tenant the account belongs to.
    pub tenant_id: Uuid,
    /// Total balance in micro-credits.
    pub balance_microcredits: i64,
    /// Amount currently reserved by active holds.
    pub reserved_microcredits: i64,
    /// Optimistic concurrency version.
    pub version: i64,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl CreditAccount {
    /// Available (unreserved) micro-credits.
    pub fn available_microcredits(&self) -> i64 {
        self.balance_microcredits
            .saturating_sub(self.reserved_microcredits)
    }
}

/// Reference to a candidate account for hold placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditAccountRef {
    /// Owner type.
    pub owner_type: CreditOwnerType,
    /// Owner ID.
    pub owner_id: Uuid,
}

/// Status of a credit hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum HoldStatus {
    /// Funds are reserved for an in-flight call.
    Held,
    /// Hold was settled for actual usage.
    Settled,
    /// Hold was explicitly released (failure/cancel).
    Released,
    /// Hold expired without settlement and was released by the reaper.
    Expired,
}

impl HoldStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Settled => "settled",
            Self::Released => "released",
            Self::Expired => "expired",
        }
    }
}

/// A reservation of micro-credits for one request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditHold {
    /// Hold ID.
    pub id: Uuid,
    /// Idempotency key / request ID (unique).
    pub request_id: String,
    /// Account the hold was placed on.
    pub account_id: Uuid,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Calling user ID, if any.
    pub user_id: Option<Uuid>,
    /// Owner type of the account.
    pub owner_type: CreditOwnerType,
    /// Owner ID of the account.
    pub owner_id: Uuid,
    /// Reserved amount in micro-credits.
    pub estimated_microcredits: i64,
    /// Final settled amount in micro-credits (if settled).
    pub settled_microcredits: Option<i64>,
    /// Current status.
    pub status: HoldStatus,
    /// Expiry timestamp for the hold.
    pub expires_at: DateTime<Utc>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Settlement/release timestamp.
    pub settled_at: Option<DateTime<Utc>>,
}

/// Types of credit ledger transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum LedgerType {
    /// Manual grant.
    Grant,
    /// Usage consumption.
    Consume,
    /// Recharge top-up.
    Topup,
    /// Refund.
    Refund,
    /// Manual adjustment.
    Adjust,
    /// Credit expiry.
    Expire,
    /// Plan included credits grant.
    PlanGrant,
    /// Plan credit expiry.
    PlanExpire,
}

impl LedgerType {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Grant => "grant",
            Self::Consume => "consume",
            Self::Topup => "topup",
            Self::Refund => "refund",
            Self::Adjust => "adjust",
            Self::Expire => "expire",
            Self::PlanGrant => "plan_grant",
            Self::PlanExpire => "plan_expire",
        }
    }
}

/// Immutable append-only credit ledger entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditTransaction {
    /// Sequential transaction ID.
    pub id: i64,
    /// Account ID.
    pub account_id: Uuid,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Account owner type.
    pub owner_type: CreditOwnerType,
    /// Account owner ID.
    pub owner_id: Uuid,
    /// Transaction type.
    pub tx_type: LedgerType,
    /// Signed amount in micro-credits.
    pub amount_microcredits: i64,
    /// Account balance after applying this entry.
    pub balance_after_microcredits: i64,
    /// Reference entity type.
    pub ref_type: Option<String>,
    /// Reference entity ID.
    pub ref_id: Option<String>,
    /// Unique idempotency key.
    pub idempotency_key: String,
    /// Operator identifier, if any.
    pub operator_id: Option<String>,
    /// Optional note.
    pub note: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Request to place a hold on the first account with sufficient balance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HoldRequest {
    /// Unique request / idempotency key.
    pub request_id: String,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Calling user ID.
    pub user_id: Option<Uuid>,
    /// Candidate accounts in priority order.
    pub accounts: Vec<CreditAccountRef>,
    /// Amount to reserve in micro-credits.
    pub estimated_microcredits: i64,
    /// Hold expiry timestamp.
    pub expires_at: DateTime<Utc>,
}

impl HoldRequest {
    /// Validate basic constraints of a hold request.
    pub fn validate(&self) -> EnterpriseResult<()> {
        if self.request_id.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "request_id must not be empty".to_string(),
            ));
        }
        if self.estimated_microcredits < 0 {
            return Err(EnterpriseError::InvalidInput(
                "estimated_microcredits must be non-negative".to_string(),
            ));
        }
        if self.accounts.is_empty() {
            return Err(EnterpriseError::InsufficientCredits {
                required: self.estimated_microcredits,
                available: 0,
            });
        }
        Ok(())
    }
}

/// Request to settle a hold with actual usage details.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleRequest {
    /// Hold ID to settle.
    pub hold_id: Uuid,
    /// Actual cost in micro-credits.
    pub actual_microcredits: i64,
    /// Usage record to persist atomically with settlement.
    pub usage: UsageRecord,
}

/// Request to apply a non-usage credit change (grant, topup, refund, adjust).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyCreditRequest {
    /// Account owner type.
    pub owner_type: CreditOwnerType,
    /// Account owner ID.
    pub owner_id: Uuid,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Signed amount in micro-credits.
    pub amount_microcredits: i64,
    /// Ledger entry type.
    pub tx_type: LedgerType,
    /// Reference entity type.
    pub ref_type: Option<String>,
    /// Reference entity ID.
    pub ref_id: Option<String>,
    /// Unique idempotency key.
    pub idempotency_key: String,
    /// Operator identifier.
    pub operator_id: Option<String>,
    /// Optional note.
    pub note: Option<String>,
}

impl ApplyCreditRequest {
    /// Validate basic constraints.
    pub fn validate(&self) -> EnterpriseResult<()> {
        if self.amount_microcredits == 0 {
            return Err(EnterpriseError::InvalidInput(
                "amount_microcredits must not be zero".to_string(),
            ));
        }
        if self.idempotency_key.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "idempotency_key must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}

/// Filter for listing ledger transactions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionFilter {
    /// Restrict to a tenant.
    pub tenant_id: Option<Uuid>,
    /// Restrict to an owner type.
    pub owner_type: Option<CreditOwnerType>,
    /// Restrict to an owner ID.
    pub owner_id: Option<Uuid>,
    /// Restrict to a transaction type.
    pub tx_type: Option<LedgerType>,
    /// Restrict to transactions created at or after this time.
    pub from: Option<DateTime<Utc>>,
    /// Restrict to transactions created before this time.
    pub to: Option<DateTime<Utc>>,
    /// Pagination limit.
    pub limit: Option<i64>,
    /// Pagination offset.
    pub offset: Option<i64>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Usage
// ─────────────────────────────────────────────────────────────────────────────

/// Source of the token counts used for billing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TokenSource {
    /// Token counts returned by the upstream provider.
    Provider,
    /// Token counts computed with a tokenizer.
    Tokenizer,
    /// Heuristically estimated token counts.
    Estimated,
}

impl TokenSource {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Tokenizer => "tokenizer",
            Self::Estimated => "estimated",
        }
    }
}

/// Billing state of a usage record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BillingStatus {
    /// Pending settlement.
    Pending,
    /// Settled against a hold.
    Settled,
    /// Released without charge.
    Released,
    /// Failed call, nothing charged.
    Failed,
    /// Actual usage exceeded collectable balance.
    Shortfall,
}

impl BillingStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled => "settled",
            Self::Released => "released",
            Self::Failed => "failed",
            Self::Shortfall => "shortfall",
        }
    }
}

/// Outcome status of a usage record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UsageStatus {
    /// Call succeeded.
    Success,
    /// Call failed.
    Failed,
    /// Call was cancelled.
    Cancelled,
}

impl UsageStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A single metered usage record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Record ID.
    pub id: Uuid,
    /// Unique request / idempotency key.
    pub request_id: String,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Calling user ID.
    pub user_id: Option<Uuid>,
    /// Agent ID, if the call came from an agent.
    pub agent_id: Option<String>,
    /// Session ID, if available.
    pub session_id: Option<String>,
    /// Provider name.
    pub provider: String,
    /// Model name.
    pub model: String,
    /// Prompt tokens.
    pub prompt_tokens: u32,
    /// Completion tokens.
    pub completion_tokens: u32,
    /// Cached prompt tokens.
    pub cached_tokens: u32,
    /// Reasoning tokens.
    pub reasoning_tokens: u32,
    /// Total tokens.
    pub total_tokens: u32,
    /// Applied price rule ID.
    pub price_id: Option<Uuid>,
    /// Currency of the price snapshot.
    pub currency: Currency,
    /// Credit rate snapshot (micro-credits per fiat unit).
    pub credit_rate_snapshot: i64,
    /// Input cost in micro-credits.
    pub input_microcredits: i64,
    /// Output cost in micro-credits.
    pub output_microcredits: i64,
    /// Total cost in micro-credits.
    pub total_microcredits: i64,
    /// Token count source.
    pub token_source: TokenSource,
    /// Billing state.
    pub billing_status: BillingStatus,
    /// Call outcome.
    pub status: UsageStatus,
    /// Error message for failed calls.
    pub error_message: Option<String>,
    /// Associated hold ID, if any.
    pub hold_id: Option<Uuid>,
    /// When the call occurred.
    pub occurred_at: DateTime<Utc>,
}

/// Filter for querying usage records.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageFilter {
    /// Restrict to a tenant.
    pub tenant_id: Option<Uuid>,
    /// Restrict to a user.
    pub user_id: Option<Uuid>,
    /// Restrict to an agent.
    pub agent_id: Option<String>,
    /// Restrict to a provider.
    pub provider: Option<String>,
    /// Restrict to a model.
    pub model: Option<String>,
    /// Restrict to a call status.
    pub status: Option<UsageStatus>,
    /// Restrict to a billing status.
    pub billing_status: Option<BillingStatus>,
    /// Start time (inclusive).
    pub from: Option<DateTime<Utc>>,
    /// End time (exclusive).
    pub to: Option<DateTime<Utc>>,
    /// Pagination limit.
    pub limit: Option<i64>,
    /// Pagination offset.
    pub offset: Option<i64>,
}

/// Aggregate usage totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSummary {
    /// Total calls.
    pub total_calls: i64,
    /// Successful calls.
    pub success_calls: i64,
    /// Failed or cancelled calls.
    pub failed_calls: i64,
    /// Total prompt tokens.
    pub prompt_tokens: i64,
    /// Total completion tokens.
    pub completion_tokens: i64,
    /// Total tokens.
    pub total_tokens: i64,
    /// Total credits consumed (micro-credits).
    pub total_microcredits: i64,
}

/// Dimension to group usage reports by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UsageGroupBy {
    /// Group by model.
    Model,
    /// Group by user.
    User,
    /// Group by day.
    Day,
}

/// One grouped row in usage reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGroupRow {
    /// Group key.
    pub key: String,
    /// Aggregated metrics for the group.
    pub summary: UsageSummary,
}

// ─────────────────────────────────────────────────────────────────────────────
// Budgets
// ─────────────────────────────────────────────────────────────────────────────

/// Scope a budget limit applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BudgetScopeType {
    /// Tenant-wide.
    Tenant,
    /// Per user.
    User,
    /// Per agent.
    Agent,
    /// Per session.
    Session,
}

impl BudgetScopeType {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::User => "user",
            Self::Agent => "agent",
            Self::Session => "session",
        }
    }
}

/// Time window a budget applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BudgetPeriod {
    /// Current session.
    Session,
    /// Current UTC day.
    Daily,
    /// Current UTC calendar month.
    Monthly,
}

impl BudgetPeriod {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Daily => "daily",
            Self::Monthly => "monthly",
        }
    }
}

/// A budget rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetRule {
    /// Unique rule ID.
    pub id: Uuid,
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Scope type.
    pub scope_type: BudgetScopeType,
    /// Scope identifier (tenant ID, user ID, agent ID or session ID as string).
    pub scope_id: String,
    /// Budget period.
    pub period: BudgetPeriod,
    /// Maximum micro-credits in the period.
    pub max_microcredits: Option<i64>,
    /// Maximum tokens in the period.
    pub max_tokens: Option<u64>,
    /// Whether the rule is enabled.
    pub enabled: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl BudgetRule {
    /// Create a validated budget rule.
    pub fn new(
        tenant_id: Uuid,
        scope_type: BudgetScopeType,
        scope_id: impl Into<String>,
        period: BudgetPeriod,
        max_microcredits: Option<i64>,
        max_tokens: Option<u64>,
    ) -> EnterpriseResult<Self> {
        let scope_id = scope_id.into();
        if scope_id.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "scope_id must not be empty".to_string(),
            ));
        }
        if max_microcredits.is_none() && max_tokens.is_none() {
            return Err(EnterpriseError::InvalidInput(
                "budget rule requires at least one limit".to_string(),
            ));
        }
        if max_microcredits.map(|v| v < 0).unwrap_or(false) {
            return Err(EnterpriseError::InvalidInput(
                "max_microcredits must be non-negative".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            tenant_id,
            scope_type,
            scope_id,
            period,
            max_microcredits,
            max_tokens,
            enabled: true,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Pre-call budget and quota check input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetCheck {
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Calling user ID.
    pub user_id: Option<Uuid>,
    /// Agent ID.
    pub agent_id: Option<String>,
    /// Session ID.
    pub session_id: Option<String>,
    /// Estimated cost of the upcoming call in micro-credits.
    pub requested_microcredits: i64,
    /// Maximum tokens the upcoming call may consume.
    pub requested_tokens: u64,
    /// Reference time.
    pub now: DateTime<Utc>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Plans and statements
// ─────────────────────────────────────────────────────────────────────────────

/// Billing period of a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PlanPeriod {
    /// Monthly subscription.
    Monthly,
    /// Yearly subscription.
    Yearly,
}

impl PlanPeriod {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Yearly => "yearly",
        }
    }
}

/// A subscription plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    /// Plan ID.
    pub id: Uuid,
    /// Unique plan code.
    pub code: String,
    /// Display name.
    pub name: String,
    /// Price in fiat minor units.
    pub price_minor: i64,
    /// Currency of the price.
    pub currency: Currency,
    /// Billing period.
    pub period: PlanPeriod,
    /// Credits included per period (micro-credits).
    pub included_microcredits: i64,
    /// Whether overage consumption beyond included credits is allowed.
    pub overage_allowed: bool,
    /// Optional quota limits (JSON).
    pub quota_limits: Option<Value>,
    /// Optional feature flags (JSON).
    pub features: Option<Value>,
    /// Whether the plan can be subscribed to.
    pub enabled: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl Plan {
    /// Create a validated subscription plan (no credits included upfront).
    pub fn new(
        code: impl Into<String>,
        name: impl Into<String>,
        price_minor: i64,
        currency: Currency,
        period: PlanPeriod,
        included_microcredits: i64,
        overage_allowed: bool,
    ) -> EnterpriseResult<Self> {
        let code = code.into().trim().to_lowercase();
        let name = name.into();
        if code.is_empty() || name.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "plan code and name must not be empty".to_string(),
            ));
        }
        if price_minor < 0 || included_microcredits < 0 {
            return Err(EnterpriseError::InvalidInput(
                "plan price and included credits must be non-negative".to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            code,
            name,
            price_minor,
            currency,
            period,
            included_microcredits,
            overage_allowed,
            quota_limits: None,
            features: None,
            enabled: true,
            created_at: now,
            updated_at: now,
        })
    }
}

/// Status of a subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SubscriptionStatus {
    /// Subscription is active.
    Active,
    /// Payment is overdue.
    PastDue,
    /// Subscription was canceled.
    Canceled,
    /// Subscription period expired and was not renewed.
    Expired,
}

impl SubscriptionStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::PastDue => "past_due",
            Self::Canceled => "canceled",
            Self::Expired => "expired",
        }
    }
}

/// A tenant or user subscription.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Subscription {
    /// Subscription ID.
    pub id: Uuid,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Optional user ID (user-scoped subscription).
    pub user_id: Option<Uuid>,
    /// Subscribed plan ID.
    pub plan_id: Uuid,
    /// Status.
    pub status: SubscriptionStatus,
    /// Current period start.
    pub current_period_start: DateTime<Utc>,
    /// Current period end (exclusive).
    pub current_period_end: DateTime<Utc>,
    /// Whether the subscription auto-renews.
    pub auto_renew: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Status of a billing statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum StatementStatus {
    /// Draft, not yet issued.
    Draft,
    /// Issued to the tenant.
    Issued,
    /// Paid.
    Paid,
    /// Voided.
    Void,
}

impl StatementStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Issued => "issued",
            Self::Paid => "paid",
            Self::Void => "void",
        }
    }
}

/// A periodic billing statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingStatement {
    /// Statement ID.
    pub id: Uuid,
    /// Human readable statement number (unique).
    pub statement_no: String,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Optional user ID.
    pub user_id: Option<Uuid>,
    /// Period start (inclusive).
    pub period_start: DateTime<Utc>,
    /// Period end (exclusive).
    pub period_end: DateTime<Utc>,
    /// Statement currency.
    pub currency: Currency,
    /// Opening balance in micro-credits.
    pub opening_microcredits: i64,
    /// Credits granted in the period.
    pub granted_microcredits: i64,
    /// Credits topped up in the period.
    pub topup_microcredits: i64,
    /// Credits consumed in the period.
    pub consumed_microcredits: i64,
    /// Credits refunded in the period.
    pub refunded_microcredits: i64,
    /// Closing balance in micro-credits.
    pub closing_microcredits: i64,
    /// Overage amount in fiat minor units.
    pub overage_amount_minor: i64,
    /// Statement status.
    pub status: StatementStatus,
    /// Issue timestamp.
    pub issued_at: Option<DateTime<Utc>>,
    /// Due timestamp.
    pub due_at: Option<DateTime<Utc>>,
    /// Payment timestamp.
    pub paid_at: Option<DateTime<Utc>>,
    /// Void timestamp.
    pub voided_at: Option<DateTime<Utc>>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// One line item on a billing statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvoiceLine {
    /// Line ID.
    pub id: Uuid,
    /// Owning statement ID.
    pub statement_id: Uuid,
    /// Line type (usage, subscription, topup, refund, adjustment).
    pub line_type: String,
    /// Description.
    pub description: String,
    /// Quantity.
    pub quantity: i64,
    /// Unit label.
    pub unit: String,
    /// Amount in micro-credits.
    pub amount_microcredits: i64,
    /// Amount in fiat minor units.
    pub amount_minor: i64,
    /// Currency.
    pub currency: Currency,
    /// Referenced entity ID.
    pub ref_id: Option<String>,
    /// Optional detail payload.
    pub detail: Option<Value>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Payments and recharge
// ─────────────────────────────────────────────────────────────────────────────

/// Supported payment channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum PaymentChannelKind {
    /// Alipay (f2f QR payment).
    Alipay,
    /// WeChat Pay v3 Native.
    Wechat,
}

impl PaymentChannelKind {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alipay => "alipay",
            Self::Wechat => "wechat",
        }
    }
}

/// A purchasable credit package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditPackage {
    /// Package ID.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Price currency.
    pub currency: Currency,
    /// Price in fiat minor units.
    pub price_minor: i64,
    /// Base credits in micro-credits.
    pub base_microcredits: i64,
    /// Bonus credits in micro-credits.
    pub bonus_microcredits: i64,
    /// Whether purchasable.
    pub enabled: bool,
    /// Display sort order.
    pub sort_order: i32,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl CreditPackage {
    /// Validate and create a credit package.
    pub fn new(
        name: impl Into<String>,
        currency: Currency,
        price_minor: i64,
        base_microcredits: i64,
        bonus_microcredits: i64,
    ) -> EnterpriseResult<Self> {
        if price_minor <= 0 || base_microcredits <= 0 || bonus_microcredits < 0 {
            return Err(EnterpriseError::InvalidInput(
                "package price and base credits must be positive; bonus must be non-negative"
                    .to_string(),
            ));
        }
        let now = Utc::now();
        Ok(Self {
            id: Uuid::now_v7(),
            name: name.into(),
            currency,
            price_minor,
            base_microcredits,
            bonus_microcredits,
            enabled: true,
            sort_order: 0,
            created_at: now,
            updated_at: now,
        })
    }

    /// Total credits granted by this package.
    pub fn total_microcredits(&self) -> i64 {
        self.base_microcredits
            .saturating_add(self.bonus_microcredits)
    }
}

/// Status of a recharge order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OrderStatus {
    /// Awaiting payment.
    Pending,
    /// Payment confirmed.
    Paid,
    /// Payment failed.
    Failed,
    /// Order expired before payment.
    Expired,
    /// Refund in progress.
    Refunding,
    /// Fully refunded.
    Refunded,
}

impl OrderStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Paid => "paid",
            Self::Failed => "failed",
            Self::Expired => "expired",
            Self::Refunding => "refunding",
            Self::Refunded => "refunded",
        }
    }
}

/// A recharge / top-up order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RechargeOrder {
    /// Order ID.
    pub id: Uuid,
    /// Unique order number.
    pub order_no: String,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// User ID.
    pub user_id: Option<Uuid>,
    /// Optional package ID.
    pub package_id: Option<Uuid>,
    /// Order currency.
    pub currency: Currency,
    /// Amount to pay in fiat minor units.
    pub amount_minor: i64,
    /// Base credits granted on payment (micro-credits).
    pub base_microcredits: i64,
    /// Bonus credits granted on payment (micro-credits).
    pub bonus_microcredits: i64,
    /// Payment channel.
    pub channel: PaymentChannelKind,
    /// Order status.
    pub status: OrderStatus,
    /// Optional idempotency key.
    pub idempotency_key: Option<String>,
    /// Channel transaction ID once paid.
    pub channel_txn_id: Option<String>,
    /// QR code / payment URL returned by the channel.
    pub qr_code: Option<String>,
    /// Payment timestamp.
    pub paid_at: Option<DateTime<Utc>>,
    /// Expiry timestamp.
    pub expires_at: DateTime<Utc>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl RechargeOrder {
    /// Total credits granted on payment.
    pub fn total_microcredits(&self) -> i64 {
        self.base_microcredits
            .saturating_add(self.bonus_microcredits)
    }
}

/// Record of a payment channel transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentTransaction {
    /// Transaction ID.
    pub id: Uuid,
    /// Order ID.
    pub order_id: Uuid,
    /// Channel.
    pub channel: PaymentChannelKind,
    /// Channel transaction ID (unique).
    pub channel_txn_id: String,
    /// Paid amount in fiat minor units.
    pub amount_minor: i64,
    /// Currency.
    pub currency: Currency,
    /// Status (`success` / `failed`).
    pub status: String,
    /// Raw notification payload.
    pub raw_notify: Option<Value>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Status of a refund.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum RefundStatus {
    /// Refund submitted to channel.
    Pending,
    /// Refund completed.
    Success,
    /// Refund failed.
    Failed,
}

impl RefundStatus {
    /// String representation used in persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Success => "success",
            Self::Failed => "failed",
        }
    }
}

/// A refund record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentRefund {
    /// Refund ID.
    pub id: Uuid,
    /// Unique refund number.
    pub refund_no: String,
    /// Order ID.
    pub order_id: Uuid,
    /// Tenant ID.
    pub tenant_id: Uuid,
    /// Refund amount in fiat minor units.
    pub amount_minor: i64,
    /// Credits to reverse in micro-credits.
    pub microcredits_to_reverse: i64,
    /// Currency.
    pub currency: Currency,
    /// Channel refund ID.
    pub channel_refund_id: Option<String>,
    /// Status.
    pub status: RefundStatus,
    /// Reason.
    pub reason: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Persisted webhook event for replay protection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentWebhookEvent {
    /// Event ID.
    pub id: Uuid,
    /// Channel.
    pub channel: PaymentChannelKind,
    /// Provider event identifier (unique per channel).
    pub provider_event_id: String,
    /// Event type.
    pub event_type: Option<String>,
    /// Payload.
    pub payload: Option<Value>,
    /// Whether the event has been processed.
    pub processed: bool,
    /// Processing timestamp.
    pub processed_at: Option<DateTime<Utc>>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Non-secret payment channel configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentChannelSetting {
    /// Setting ID.
    pub id: Uuid,
    /// Channel kind.
    pub channel: PaymentChannelKind,
    /// Whether channel is enabled.
    pub enabled: bool,
    /// Whether sandbox mode is enabled.
    pub sandbox: bool,
    /// Supported currency.
    pub currency: Currency,
    /// Non-secret configuration (app_id, mch_id, cert serial, notify URL, ...).
    pub config: Option<Value>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}
