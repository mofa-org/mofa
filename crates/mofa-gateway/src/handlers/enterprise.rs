//! Enterprise billing closed-loop HTTP API.
//!
//! Mounted under `/api/v1` when [`crate::state::AppState::with_enterprise`]
//! has been configured. Admin routes require an API key carrying the `admin`
//! scope (or a platform-administrator key); tenant-facing routes use the
//! authenticated key's tenant scope. Payment webhooks are unauthenticated but
//! cryptographically verified by the configured payment channel.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use mofa_foundation::enterprise::EnterpriseServices;
use mofa_kernel::enterprise::{
    ApplyCreditRequest, AuditLog, BillingMode, BudgetCheck, BudgetPeriod, BudgetRule,
    BudgetScopeType, CreditOwnerType, CreditPackage, CreditRate, CreditTransaction, Currency,
    EnterpriseError, EnterpriseResult, LedgerType, OrderStatus, PaymentChannelKind,
    PaymentChannelSetting, Plan, PlanPeriod, PriceRule, RechargeOrder, StatementStatus,
    Subscription, Tenant, TenantContext, TransactionFilter, UsageFilter, UsageGroupBy,
    UsageGroupRow, UsageRecord, UsageSummary, UserRole, UserStatus,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::GatewayError;
use crate::state::AppState;

pub(crate) type ApiResult<T> = Result<T, GatewayError>;

pub(crate) fn services(state: &AppState) -> ApiResult<&Arc<EnterpriseServices>> {
    state
        .enterprise
        .as_ref()
        .ok_or(GatewayError::NotConfigured("enterprise billing"))
}

fn extract_raw_key(headers: &HeaderMap) -> ApiResult<String> {
    if let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) {
        let value = auth
            .to_str()
            .map_err(|_| EnterpriseError::Unauthorized("invalid Authorization header".into()))?;
        let value = value.trim();
        if let Some(token) = value
            .strip_prefix("Bearer ")
            .or_else(|| value.strip_prefix("bearer "))
        {
            let token = token.trim();
            if !token.is_empty() {
                return Ok(token.to_string());
            }
        }
        return Err(EnterpriseError::Unauthorized(
            "Authorization header must use Bearer scheme".into(),
        )
        .into());
    }
    if let Some(key) = headers.get("x-api-key") {
        let token = key
            .to_str()
            .map_err(|_| EnterpriseError::Unauthorized("invalid x-api-key header".into()))?;
        if !token.trim().is_empty() {
            return Ok(token.trim().to_string());
        }
    }
    Err(EnterpriseError::Unauthorized("missing API key".into()).into())
}

pub(crate) async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> ApiResult<TenantContext> {
    let svc = services(state)?;
    let raw_key = extract_raw_key(headers)?;
    Ok(svc.identity.authenticate(&raw_key).await?)
}

pub(crate) fn require_admin(ctx: &TenantContext) -> ApiResult<()> {
    if ctx.is_platform_admin || ctx.has_scope("admin") || ctx.scopes.iter().any(|s| s == "*") {
        Ok(())
    } else {
        Err(EnterpriseError::Forbidden("admin scope required".into()).into())
    }
}

fn require_platform_admin(ctx: &TenantContext) -> ApiResult<()> {
    if ctx.is_platform_admin {
        Ok(())
    } else {
        Err(EnterpriseError::Forbidden("platform administrator required".into()).into())
    }
}

pub(crate) fn resolve_tenant(ctx: &TenantContext, requested: Option<Uuid>) -> ApiResult<Uuid> {
    match requested {
        Some(id) => {
            if ctx.is_platform_admin || id == ctx.tenant_id {
                Ok(id)
            } else {
                Err(
                    EnterpriseError::Forbidden("cannot access another tenant's resources".into())
                        .into(),
                )
            }
        }
        None => {
            if ctx.tenant_id.is_nil() && !ctx.is_platform_admin {
                Err(EnterpriseError::Forbidden("tenant scope required".into()).into())
            } else {
                Ok(ctx.tenant_id)
            }
        }
    }
}

fn require_tenant_admin(ctx: &TenantContext, tenant_id: Uuid) -> ApiResult<()> {
    require_admin(ctx)?;
    if ctx.is_platform_admin || ctx.tenant_id == tenant_id {
        Ok(())
    } else {
        Err(EnterpriseError::Forbidden("cannot manage another tenant".into()).into())
    }
}

fn parse_time(value: &str, field: &str) -> ApiResult<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| EnterpriseError::InvalidInput(format!("invalid {field}: {e}")).into())
}

fn optional_time(value: Option<&String>, field: &str) -> ApiResult<Option<DateTime<Utc>>> {
    match value {
        Some(v) if !v.trim().is_empty() => Ok(Some(parse_time(v, field)?)),
        _ => Ok(None),
    }
}

pub(crate) async fn audit(
    svc: &EnterpriseServices,
    tenant_id: Option<Uuid>,
    ctx: &TenantContext,
    action: &str,
    resource_type: &str,
    resource_id: impl Into<String>,
    detail: Option<serde_json::Value>,
) {
    let actor_type = if ctx.is_platform_admin {
        "platform_admin"
    } else if ctx.user_id.is_some() {
        "user"
    } else {
        "api_key"
    };
    let actor_id = ctx.user_id.or(ctx.api_key_id);
    let resource_id = resource_id.into();
    if let Err(err) = svc
        .identity
        .audit(
            tenant_id,
            actor_type,
            actor_id,
            action,
            resource_type,
            &resource_id,
            None,
            None,
            detail,
        )
        .await
    {
        tracing::warn!(%err, action, "failed to append enterprise audit log");
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Request DTOs
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CreateTenantRequest {
    name: String,
    slug: String,
    #[serde(default = "default_currency")]
    billing_currency: Currency,
    billing_mode: Option<BillingMode>,
}

fn default_currency() -> Currency {
    Currency::Cny
}

#[derive(Debug, Deserialize)]
struct UpdateTenantRequest {
    name: Option<String>,
    status: Option<mofa_kernel::enterprise::TenantStatus>,
    billing_currency: Option<Currency>,
    billing_mode: Option<BillingMode>,
}

#[derive(Debug, Deserialize)]
struct CreateUserRequest {
    email: String,
    display_name: String,
    role: Option<UserRole>,
}

#[derive(Debug, Deserialize)]
struct UpdateUserRequest {
    email: Option<String>,
    display_name: Option<String>,
    role: Option<UserRole>,
    status: Option<UserStatus>,
}

#[derive(Debug, Deserialize)]
struct CreateApiKeyRequest {
    user_id: Option<Uuid>,
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
    expires_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Serialize)]
struct IssuedApiKeyResponse {
    api_key: mofa_kernel::enterprise::ApiKey,
    plaintext_key: String,
}

#[derive(Debug, Deserialize)]
struct CreatePriceRuleRequest {
    tenant_id: Option<Uuid>,
    provider: String,
    model_pattern: String,
    currency: Currency,
    input_price_micros_per_1k: i64,
    output_price_micros_per_1k: i64,
    #[serde(default)]
    cached_input_price_micros_per_1k: i64,
    effective_from: Option<DateTime<Utc>>,
    effective_to: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct CreateCreditRateRequest {
    currency: Currency,
    microcredits_per_fiat_unit: i64,
    effective_from: Option<DateTime<Utc>>,
}

#[derive(Debug, Deserialize)]
struct CreateBudgetRequest {
    tenant_id: Option<Uuid>,
    scope_type: BudgetScopeType,
    scope_id: String,
    period: BudgetPeriod,
    max_microcredits: Option<i64>,
    max_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CreditGrantRequest {
    tenant_id: Option<Uuid>,
    owner_type: Option<CreditOwnerType>,
    owner_id: Option<Uuid>,
    user_id: Option<Uuid>,
    amount_microcredits: i64,
    idempotency_key: String,
    note: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
struct UsageQuery {
    tenant_id: Option<Uuid>,
    user_id: Option<Uuid>,
    agent_id: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    status: Option<mofa_kernel::enterprise::UsageStatus>,
    billing_status: Option<mofa_kernel::enterprise::BillingStatus>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
    group_by: Option<String>,
}

impl UsageQuery {
    fn into_filter(self, tenant_id: Uuid) -> ApiResult<UsageFilter> {
        let from = optional_time(self.from.as_ref(), "from")?;
        let to = optional_time(self.to.as_ref(), "to")?;
        Ok(UsageFilter {
            tenant_id: Some(tenant_id),
            user_id: self.user_id,
            agent_id: self.agent_id,
            provider: self.provider,
            model: self.model,
            status: self.status,
            billing_status: self.billing_status,
            from,
            to,
            limit: Some(self.limit.unwrap_or(100).clamp(1, 1000)),
            offset: Some(self.offset.unwrap_or(0).max(0)),
        })
    }
}

#[derive(Debug, Deserialize, Default)]
struct ScopeQuery {
    tenant_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Default)]
struct PaginationQuery {
    tenant_id: Option<Uuid>,
    limit: Option<i64>,
    offset: Option<i64>,
}

impl PaginationQuery {
    fn limit(&self) -> i64 {
        self.limit.unwrap_or(100).clamp(1, 1000)
    }
    fn offset(&self) -> i64 {
        self.offset.unwrap_or(0).max(0)
    }
}

#[derive(Debug, Deserialize, Default)]
struct AuditQuery {
    tenant_id: Option<Uuid>,
    action: Option<String>,
    resource_type: Option<String>,
    resource_id: Option<String>,
    actor_id: Option<Uuid>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
struct TransactionQuery {
    tenant_id: Option<Uuid>,
    owner_type: Option<CreditOwnerType>,
    owner_id: Option<Uuid>,
    user_id: Option<Uuid>,
    tx_type: Option<LedgerType>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize, Default)]
struct BalanceQuery {
    tenant_id: Option<Uuid>,
    owner_type: Option<CreditOwnerType>,
    owner_id: Option<Uuid>,
    user_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct CreatePlanRequest {
    code: String,
    name: String,
    price_minor: i64,
    currency: Currency,
    period: PlanPeriod,
    included_microcredits: i64,
    #[serde(default)]
    overage_allowed: bool,
    quota_limits: Option<serde_json::Value>,
    features: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct SubscribeRequest {
    tenant_id: Option<Uuid>,
    user_id: Option<Uuid>,
    plan_code: String,
    #[serde(default = "default_true")]
    auto_renew: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CancelRequest {
    #[serde(default)]
    at_period_end: bool,
}

#[derive(Debug, Deserialize)]
struct GenerateStatementRequest {
    tenant_id: Option<Uuid>,
    user_id: Option<Uuid>,
    period_start: DateTime<Utc>,
    period_end: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
struct CreatePackageRequest {
    name: String,
    currency: Currency,
    price_minor: i64,
    base_microcredits: i64,
    #[serde(default)]
    bonus_microcredits: i64,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    sort_order: Option<i32>,
}

#[derive(Debug, Deserialize)]
struct CreateOrderRequest {
    package_id: Uuid,
    channel: PaymentChannelKind,
    idempotency_key: Option<String>,
    notify_url: Option<String>,
    user_id: Option<Uuid>,
}

#[derive(Debug, Deserialize, Default)]
struct OrdersQuery {
    tenant_id: Option<Uuid>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RefundBody {
    amount_minor: Option<i64>,
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct RechargeOrderResponse {
    order: RechargeOrder,
    #[serde(skip_serializing_if = "Option::is_none")]
    intent: Option<mofa_kernel::enterprise::PaymentIntent>,
    replayed: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// Tenants, users, API keys, audit
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/v1/admin/tenants
async fn create_tenant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateTenantRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    let mut tenant = svc
        .identity
        .create_tenant(req.name, req.slug, req.billing_currency)
        .await?;
    if let Some(mode) = req.billing_mode {
        tenant.billing_mode = mode;
        svc.identity.update_tenant(&tenant).await?;
    }
    audit(
        svc,
        Some(tenant.id),
        &ctx,
        "tenant.create",
        "tenant",
        tenant.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(tenant)))
}

/// GET /api/v1/admin/tenants
async fn list_tenants(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    Ok(Json(svc.identity.list_tenants().await?))
}

/// GET /api/v1/admin/tenants/{id}
async fn get_tenant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    Ok(Json(svc.identity.get_tenant(id).await?))
}

/// PATCH /api/v1/admin/tenants/{id}
async fn update_tenant(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateTenantRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_tenant_admin(&ctx, id)?;
    let mut tenant = svc.identity.get_tenant(id).await?;
    if let Some(name) = req.name {
        if name.trim().is_empty() {
            return Err(
                EnterpriseError::InvalidInput("tenant name must not be empty".into()).into(),
            );
        }
        tenant.name = name;
    }
    if let Some(status) = req.status {
        tenant.status = status;
    }
    if let Some(currency) = req.billing_currency {
        tenant.billing_currency = currency;
    }
    if let Some(mode) = req.billing_mode {
        tenant.billing_mode = mode;
    }
    tenant.updated_at = Utc::now();
    svc.identity.update_tenant(&tenant).await?;
    audit(
        svc,
        Some(id),
        &ctx,
        "tenant.update",
        "tenant",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(tenant))
}

/// POST /api/v1/admin/tenants/{id}/users
async fn create_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Json(req): Json<CreateUserRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_tenant_admin(&ctx, tenant_id)?;
    let user = svc
        .identity
        .create_user(
            tenant_id,
            req.email,
            req.display_name,
            req.role.unwrap_or(UserRole::Member),
        )
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "user.create",
        "user",
        user.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(user)))
}

/// GET /api/v1/admin/tenants/{id}/users
async fn list_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_tenant_admin(&ctx, tenant_id)?;
    Ok(Json(svc.identity.list_users(tenant_id).await?))
}

/// GET /api/v1/admin/users/{id}
async fn get_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let user = svc.identity.get_user(id).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != user.tenant_id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    if !ctx.is_platform_admin && !ctx.has_scope("admin") && ctx.user_id != Some(id) {
        return Err(EnterpriseError::Forbidden("cannot access another user".into()).into());
    }
    Ok(Json(user))
}

/// PATCH /api/v1/admin/users/{id}
async fn update_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateUserRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let mut user = svc.identity.get_user(id).await?;
    require_tenant_admin(&ctx, user.tenant_id)?;
    if let Some(email) = req.email {
        let email = email.trim().to_lowercase();
        if !email.contains('@') || email.starts_with('@') || email.ends_with('@') {
            return Err(EnterpriseError::InvalidInput("invalid email".into()).into());
        }
        user.email = email;
    }
    if let Some(display_name) = req.display_name {
        user.display_name = display_name;
    }
    if let Some(role) = req.role {
        user.role = role;
    }
    if let Some(status) = req.status {
        user.status = status;
    }
    user.updated_at = Utc::now();
    svc.identity.update_user(&user).await?;
    audit(
        svc,
        Some(user.tenant_id),
        &ctx,
        "user.update",
        "user",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(user))
}

/// POST /api/v1/admin/tenants/{id}/api-keys
async fn create_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
    Json(req): Json<CreateApiKeyRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_tenant_admin(&ctx, tenant_id)?;
    let issued = svc
        .identity
        .create_api_key(tenant_id, req.user_id, req.name, req.scopes, req.expires_at)
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "api_key.create",
        "api_key",
        issued.key.id.to_string(),
        Some(serde_json::json!({ "prefix": issued.key.key_prefix })),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(IssuedApiKeyResponse {
            api_key: issued.key,
            plaintext_key: issued.plaintext_key,
        }),
    ))
}

/// GET /api/v1/admin/tenants/{id}/api-keys
async fn list_api_keys(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(tenant_id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_tenant_admin(&ctx, tenant_id)?;
    Ok(Json(svc.identity.list_api_keys(tenant_id).await?))
}

/// POST /api/v1/admin/api-keys/{id}/revoke
async fn revoke_api_key(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(key_id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let key = svc
        .store
        .get_api_key(key_id)
        .await?
        .ok_or_else(|| EnterpriseError::NotFound(format!("api key {key_id}")))?;
    require_tenant_admin(&ctx, key.tenant_id)?;
    let revoked = svc.identity.revoke_api_key(key.tenant_id, key_id).await?;
    audit(
        svc,
        Some(key.tenant_id),
        &ctx,
        "api_key.revoke",
        "api_key",
        key_id.to_string(),
        None,
    )
    .await;
    Ok(Json(revoked))
}

/// GET /api/v1/admin/audit-logs
async fn list_audit_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<AuditQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = if ctx.is_platform_admin {
        query.tenant_id
    } else {
        Some(resolve_tenant(&ctx, query.tenant_id)?)
    };
    let from = optional_time(query.from.as_ref(), "from")?;
    let to = optional_time(query.to.as_ref(), "to")?;
    let limit = query.limit.unwrap_or(100).clamp(1, 1000);
    let offset = query.offset.unwrap_or(0).max(0);
    // The store currently supports tenant pagination only. Fetch the newest
    // page, apply the optional structured filters, then paginate the result.
    let fetch_limit = (offset + limit).clamp(1, 1000);
    let logs: Vec<AuditLog> = svc.store.list_audit_logs(tenant_id, fetch_limit, 0).await?;
    let filtered: Vec<AuditLog> = logs
        .into_iter()
        .filter(|log| {
            query
                .action
                .as_deref()
                .map(|value| log.action == value)
                .unwrap_or(true)
                && query
                    .resource_type
                    .as_deref()
                    .map(|value| log.resource_type == value)
                    .unwrap_or(true)
                && query
                    .resource_id
                    .as_deref()
                    .map(|value| log.resource_id == value)
                    .unwrap_or(true)
                && query
                    .actor_id
                    .map(|value| log.actor_id == Some(value))
                    .unwrap_or(true)
                && from.map(|value| log.created_at >= value).unwrap_or(true)
                && to.map(|value| log.created_at < value).unwrap_or(true)
        })
        .skip(offset as usize)
        .take(limit as usize)
        .collect();
    Ok(Json(filtered))
}

// ─────────────────────────────────────────────────────────────────────────────
// Pricing
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/v1/admin/pricing/rules
async fn create_price_rule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreatePriceRuleRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = if ctx.is_platform_admin {
        req.tenant_id
    } else {
        Some(resolve_tenant(&ctx, req.tenant_id)?)
    };
    let mut rule = PriceRule::new(
        tenant_id,
        req.provider,
        req.model_pattern,
        req.currency,
        req.input_price_micros_per_1k,
        req.output_price_micros_per_1k,
        req.cached_input_price_micros_per_1k,
    )?;
    if let Some(from) = req.effective_from {
        rule.effective_from = from;
    }
    rule.effective_to = req.effective_to;
    let created = svc.pricing.create_price_rule(rule).await?;
    audit(
        svc,
        tenant_id,
        &ctx,
        "price_rule.create",
        "price_rule",
        created.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(created)))
}

/// GET /api/v1/admin/pricing/rules
async fn list_price_rules(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = if ctx.is_platform_admin {
        query.tenant_id
    } else {
        Some(resolve_tenant(&ctx, query.tenant_id)?)
    };
    Ok(Json(svc.pricing.list_price_rules(tenant_id).await?))
}

/// GET /api/v1/admin/pricing/rules/{id}
async fn get_price_rule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let rule = svc
        .pricing
        .get_price_rule(id)
        .await?
        .ok_or_else(|| EnterpriseError::NotFound(format!("price rule {id}")))?;
    if !ctx.is_platform_admin
        && let Some(owner) = rule.tenant_id
    {
        resolve_tenant(&ctx, Some(owner))?;
    }
    Ok(Json(rule))
}

/// PUT /api/v1/admin/pricing/rules/{id}
async fn update_price_rule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(mut rule): Json<PriceRule>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let existing = svc
        .pricing
        .get_price_rule(id)
        .await?
        .ok_or_else(|| EnterpriseError::NotFound(format!("price rule {id}")))?;
    if !ctx.is_platform_admin {
        if existing.tenant_id.is_none() {
            require_platform_admin(&ctx)?;
        }
        if let Some(owner) = existing.tenant_id {
            resolve_tenant(&ctx, Some(owner))?;
        }
        rule.tenant_id = Some(ctx.tenant_id);
    }
    rule.id = id;
    rule.effective_from = existing.effective_from;
    rule.created_at = existing.created_at;
    rule.updated_at = Utc::now();
    svc.pricing.update_price_rule(&rule).await?;
    audit(
        svc,
        rule.tenant_id,
        &ctx,
        "price_rule.update",
        "price_rule",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(rule))
}

/// DELETE /api/v1/admin/pricing/rules/{id}
async fn delete_price_rule(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let existing = svc
        .pricing
        .get_price_rule(id)
        .await?
        .ok_or_else(|| EnterpriseError::NotFound(format!("price rule {id}")))?;
    if !ctx.is_platform_admin {
        if existing.tenant_id.is_none() {
            require_platform_admin(&ctx)?;
        }
        if let Some(owner) = existing.tenant_id {
            resolve_tenant(&ctx, Some(owner))?;
        }
    }
    let deleted = svc.pricing.delete_price_rule(id).await?;
    audit(
        svc,
        existing.tenant_id,
        &ctx,
        "price_rule.delete",
        "price_rule",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

/// POST /api/v1/admin/pricing/credit-rates
async fn create_credit_rate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateCreditRateRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    if let Some(from) = req.effective_from {
        let mut rate = CreditRate::new(req.currency, req.microcredits_per_fiat_unit)?;
        rate.effective_from = from;
        rate.created_at = Utc::now();
        rate.updated_at = rate.created_at;
        svc.store.create_credit_rate(&rate).await?;
        audit(
            svc,
            None,
            &ctx,
            "credit_rate.create",
            "credit_rate",
            rate.id.to_string(),
            None,
        )
        .await;
        Ok((StatusCode::CREATED, Json(rate)))
    } else {
        let rate = svc
            .pricing
            .create_credit_rate(req.currency, req.microcredits_per_fiat_unit)
            .await?;
        audit(
            svc,
            None,
            &ctx,
            "credit_rate.create",
            "credit_rate",
            rate.id.to_string(),
            None,
        )
        .await;
        Ok((StatusCode::CREATED, Json(rate)))
    }
}

#[derive(Debug, Deserialize, Default)]
struct RateQuery {
    currency: Option<Currency>,
}

/// GET /api/v1/admin/pricing/credit-rates
async fn list_credit_rates(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<RateQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    Ok(Json(svc.pricing.list_credit_rates(query.currency).await?))
}

// ─────────────────────────────────────────────────────────────────────────────
// Budgets
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/v1/admin/budgets
async fn upsert_budget(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateBudgetRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, req.tenant_id)?;
    let rule = BudgetRule::new(
        tenant_id,
        req.scope_type,
        req.scope_id,
        req.period,
        req.max_microcredits,
        req.max_tokens,
    )?;
    svc.budgets.upsert_budget(&rule).await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "budget.upsert",
        "budget",
        rule.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(rule)))
}

/// GET /api/v1/admin/budgets
async fn list_budgets(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(svc.budgets.list_budgets(tenant_id).await?))
}

/// DELETE /api/v1/admin/budgets/{id}
async fn delete_budget(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    if !ctx.is_platform_admin {
        let rules = svc.budgets.list_budgets(ctx.tenant_id).await?;
        if !rules.iter().any(|r| r.id == id) {
            return Err(EnterpriseError::NotFound(format!("budget rule {id}")).into());
        }
    }
    let deleted = svc.budgets.delete_budget(id).await?;
    audit(
        svc,
        if ctx.is_platform_admin {
            None
        } else {
            Some(ctx.tenant_id)
        },
        &ctx,
        "budget.delete",
        "budget",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

// ─────────────────────────────────────────────────────────────────────────────
// Usage and reports
// ─────────────────────────────────────────────────────────────────────────────

/// GET /api/v1/admin/usage
async fn list_usage(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<UsageQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    let filter = UsageQuery {
        tenant_id: None,
        ..query
    }
    .into_filter(tenant_id)?;
    let records: Vec<UsageRecord> = svc.store.list_usage(&filter).await?;
    Ok(Json(records))
}

/// GET /api/v1/admin/usage/summary
async fn usage_summary(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<UsageQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    let filter = UsageQuery {
        tenant_id: None,
        ..query
    }
    .into_filter(tenant_id)?;
    let summary: UsageSummary = svc.store.summarize_usage(&filter).await?;
    Ok(Json(summary))
}

#[derive(Debug, Serialize)]
struct UsageReport {
    group_by: String,
    summary: UsageSummary,
    groups: Vec<UsageGroupRow>,
}

/// GET /api/v1/admin/reports/usage
async fn usage_report(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<UsageQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    let group_name = query
        .group_by
        .clone()
        .unwrap_or_else(|| "model".to_string())
        .to_lowercase();
    let group_by = match group_name.as_str() {
        "model" => UsageGroupBy::Model,
        "user" => UsageGroupBy::User,
        "day" => UsageGroupBy::Day,
        other => {
            return Err(EnterpriseError::InvalidInput(format!(
                "unsupported group_by '{other}' (expected model, user or day)"
            ))
            .into());
        }
    };
    let filter = UsageQuery {
        tenant_id: None,
        ..query
    }
    .into_filter(tenant_id)?;
    let summary = svc.store.summarize_usage(&filter).await?;
    let groups = svc.store.usage_by_group(&filter, group_by).await?;
    Ok(Json(UsageReport {
        group_by: group_name,
        summary,
        groups,
    }))
}

// ─────────────────────────────────────────────────────────────────────────────
// Quotas
// ─────────────────────────────────────────────────────────────────────────────

fn tenant_context_id(ctx: &TenantContext, requested: Option<Uuid>) -> ApiResult<Uuid> {
    let tenant = resolve_tenant(ctx, requested)?;
    if tenant.is_nil() {
        return Err(EnterpriseError::InvalidInput(
            "a tenant_id is required for platform administrators".into(),
        )
        .into());
    }
    Ok(tenant)
}

/// GET /api/v1/quotas
async fn get_quotas(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = tenant_context_id(&ctx, query.tenant_id)?;
    Ok(Json(svc.quotas.summary(tenant_id, Utc::now()).await?))
}

/// GET /api/v1/admin/quotas
async fn admin_get_quotas(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = tenant_context_id(&ctx, query.tenant_id)?;
    Ok(Json(svc.quotas.summary(tenant_id, Utc::now()).await?))
}

#[derive(Debug, Deserialize)]
struct QuotaCheckRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    #[serde(default)]
    user_id: Option<Uuid>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    requested_microcredits: i64,
    #[serde(default)]
    requested_tokens: u64,
}

/// POST /api/v1/quotas/check
async fn check_quota(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<QuotaCheckRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = tenant_context_id(&ctx, req.tenant_id)?;
    let user_id = match (ctx.user_id, req.user_id) {
        (Some(caller), Some(requested)) if caller != requested && !ctx.is_platform_admin => {
            return Err(
                EnterpriseError::Forbidden("cannot check quota for another user".into()).into(),
            );
        }
        (Some(caller), None) => Some(caller),
        (_, requested) => requested,
    };
    svc.budgets
        .check_budget(&BudgetCheck {
            tenant_id,
            user_id,
            agent_id: req.agent_id,
            session_id: req.session_id,
            requested_microcredits: req.requested_microcredits,
            requested_tokens: req.requested_tokens,
            now: Utc::now(),
        })
        .await?;
    Ok(Json(serde_json::json!({ "allowed": true })))
}

// ─────────────────────────────────────────────────────────────────────────────
// Credits
// ─────────────────────────────────────────────────────────────────────────────

/// GET /api/v1/credits/balance
async fn credit_balance(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<BalanceQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    let mut owner_type = query.owner_type;
    let mut owner_id = query.owner_id;
    if let Some(uid) = query.user_id {
        owner_type = Some(CreditOwnerType::User);
        owner_id = Some(uid);
    }
    if owner_type.is_none() {
        if let Some(uid) = ctx.user_id {
            owner_type = Some(CreditOwnerType::User);
            owner_id = Some(uid);
        } else {
            owner_type = Some(CreditOwnerType::Tenant);
            owner_id = Some(tenant_id);
        }
    }
    let owner_type = owner_type.unwrap_or(CreditOwnerType::Tenant);
    let owner_id = owner_id.unwrap_or_else(|| match owner_type {
        CreditOwnerType::Tenant => tenant_id,
        CreditOwnerType::User => ctx.user_id.unwrap_or(Uuid::nil()),
        _ => tenant_id,
    });
    if !ctx.is_platform_admin && ctx.tenant_id != tenant_id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    if !ctx.is_platform_admin && !ctx.has_scope("admin") {
        if owner_type == CreditOwnerType::User && ctx.user_id != Some(owner_id) {
            return Err(EnterpriseError::Forbidden("cannot access another user".into()).into());
        }
        if owner_type == CreditOwnerType::Tenant && ctx.user_id.is_some() {
            return Err(EnterpriseError::Forbidden(
                "tenant pool balance requires an admin key".into(),
            )
            .into());
        }
    }
    if owner_type == CreditOwnerType::User {
        let user = svc.identity.get_user(owner_id).await?;
        if user.tenant_id != tenant_id {
            return Err(EnterpriseError::Forbidden("user belongs to another tenant".into()).into());
        }
    }
    let account = svc.credits.get_account(owner_type, owner_id).await?;
    Ok(Json(account))
}

/// GET /api/v1/credits/transactions
async fn credit_transactions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<TransactionQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    if !ctx.is_platform_admin && !ctx.has_scope("admin") && ctx.user_id.is_none() {
        return Err(EnterpriseError::Forbidden(
            "self-service ledger access requires a user-scoped key".into(),
        )
        .into());
    }
    let (owner_type, owner_id) = if ctx.is_platform_admin || ctx.has_scope("admin") {
        (query.owner_type, query.owner_id)
    } else {
        (
            Some(CreditOwnerType::User),
            Some(ctx.user_id.unwrap_or(Uuid::nil())),
        )
    };
    let filter = TransactionFilter {
        tenant_id: Some(tenant_id),
        owner_type,
        owner_id,
        tx_type: query.tx_type,
        from: optional_time(query.from.as_ref(), "from")?,
        to: optional_time(query.to.as_ref(), "to")?,
        limit: Some(query.limit.unwrap_or(100).clamp(1, 1000)),
        offset: Some(query.offset.unwrap_or(0).max(0)),
    };
    let txs: Vec<CreditTransaction> = svc.credits.list_transactions(&filter).await?;
    Ok(Json(txs))
}

/// POST /api/v1/admin/credits/grant
async fn grant_credits(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreditGrantRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, req.tenant_id)?;
    let (owner_type, owner_id) = resolve_owner(&req, tenant_id)?;
    if req.amount_microcredits <= 0 {
        return Err(EnterpriseError::InvalidInput("grant amount must be positive".into()).into());
    }
    verify_owner(svc, tenant_id, owner_type, owner_id).await?;
    let operator = ctx.user_id.or(ctx.api_key_id).map(|id| id.to_string());
    let tx = svc
        .credits
        .grant(
            tenant_id,
            owner_type,
            owner_id,
            req.amount_microcredits,
            req.idempotency_key,
            operator,
            req.note,
        )
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "credits.grant",
        "credit_account",
        owner_id.to_string(),
        Some(serde_json::json!({ "amount_microcredits": req.amount_microcredits })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(tx)))
}

/// POST /api/v1/admin/credits/adjust
async fn adjust_credits(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreditGrantRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, req.tenant_id)?;
    let (owner_type, owner_id) = resolve_owner(&req, tenant_id)?;
    verify_owner(svc, tenant_id, owner_type, owner_id).await?;
    let operator = ctx.user_id.or(ctx.api_key_id).map(|id| id.to_string());
    let tx = svc
        .credits
        .adjust(
            tenant_id,
            owner_type,
            owner_id,
            req.amount_microcredits,
            req.idempotency_key,
            operator,
            req.note,
        )
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "credits.adjust",
        "credit_account",
        owner_id.to_string(),
        Some(serde_json::json!({ "amount_microcredits": req.amount_microcredits })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(tx)))
}

fn resolve_owner(req: &CreditGrantRequest, tenant_id: Uuid) -> ApiResult<(CreditOwnerType, Uuid)> {
    if let Some(uid) = req.user_id {
        return Ok((CreditOwnerType::User, uid));
    }
    match req.owner_type.unwrap_or(CreditOwnerType::Tenant) {
        CreditOwnerType::Tenant => Ok((CreditOwnerType::Tenant, req.owner_id.unwrap_or(tenant_id))),
        CreditOwnerType::User => {
            let uid = req.owner_id.ok_or_else(|| {
                EnterpriseError::InvalidInput("user owner requires owner_id or user_id".into())
            })?;
            Ok((CreditOwnerType::User, uid))
        }
        other => Err(EnterpriseError::InvalidInput(format!(
            "unsupported owner_type {}",
            other.as_str()
        ))
        .into()),
    }
}

async fn verify_owner(
    svc: &EnterpriseServices,
    tenant_id: Uuid,
    owner_type: CreditOwnerType,
    owner_id: Uuid,
) -> ApiResult<()> {
    match owner_type {
        CreditOwnerType::Tenant => {
            if owner_id != tenant_id {
                return Err(EnterpriseError::InvalidInput(
                    "tenant owner_id must match tenant_id".into(),
                )
                .into());
            }
        }
        CreditOwnerType::User => {
            let user = svc.identity.get_user(owner_id).await?;
            if user.tenant_id != tenant_id {
                return Err(
                    EnterpriseError::Forbidden("user belongs to another tenant".into()).into(),
                );
            }
        }
        other => {
            return Err(EnterpriseError::InvalidInput(format!(
                "unsupported owner_type {}",
                other.as_str()
            ))
            .into());
        }
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Plans and subscriptions
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/v1/admin/plans
async fn create_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreatePlanRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    let mut plan = Plan::new(
        req.code,
        req.name,
        req.price_minor,
        req.currency,
        req.period,
        req.included_microcredits,
        req.overage_allowed,
    )?;
    plan.quota_limits = req.quota_limits;
    plan.features = req.features;
    let created = svc.billing.create_plan(plan).await?;
    audit(
        svc,
        None,
        &ctx,
        "plan.create",
        "plan",
        created.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(created)))
}

/// GET /api/v1/admin/plans
async fn list_plans(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    Ok(Json(svc.billing.list_plans().await?))
}

/// GET /api/v1/admin/plans/{id}
async fn get_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    if !ctx.is_platform_admin && ctx.tenant_id.is_nil() {
        return Err(EnterpriseError::Unauthorized("tenant scope required".into()).into());
    }
    Ok(Json(svc.billing.get_plan(id).await?))
}

/// PUT /api/v1/admin/plans/{id}
async fn update_plan(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(mut plan): Json<Plan>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    let existing = svc.billing.get_plan(id).await?;
    plan.id = id;
    plan.created_at = existing.created_at;
    plan.updated_at = Utc::now();
    svc.billing.update_plan(&plan).await?;
    audit(svc, None, &ctx, "plan.update", "plan", id.to_string(), None).await;
    Ok(Json(plan))
}

/// GET /api/v1/subscriptions
async fn list_subscriptions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ScopeQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    if !ctx.is_platform_admin && !ctx.has_scope("admin") {
        // Restrict non-admin keys to their own subscriptions.
        let subs = svc.billing.list_subscriptions(tenant_id).await?;
        let filtered: Vec<Subscription> = subs
            .into_iter()
            .filter(|s| ctx.user_id.is_none() || s.user_id == ctx.user_id || s.user_id.is_none())
            .collect();
        return Ok(Json(filtered));
    }
    Ok(Json(svc.billing.list_subscriptions(tenant_id).await?))
}

/// POST /api/v1/subscriptions
async fn create_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<SubscribeRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, req.tenant_id)?;
    let user_id = if ctx.is_platform_admin || ctx.has_scope("admin") {
        req.user_id
    } else {
        if req.user_id.is_some() && req.user_id != ctx.user_id {
            return Err(EnterpriseError::Forbidden(
                "cannot subscribe on behalf of another user".into(),
            )
            .into());
        }
        ctx.user_id
    };
    let sub = svc
        .billing
        .subscribe(tenant_id, user_id, &req.plan_code, req.auto_renew)
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "subscription.create",
        "subscription",
        sub.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(sub)))
}

/// GET /api/v1/subscriptions/{id}
async fn get_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let sub = svc.billing.get_subscription(id).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != sub.tenant_id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    if !ctx.is_platform_admin
        && !ctx.has_scope("admin")
        && let Some(uid) = sub.user_id
        && ctx.user_id != Some(uid)
    {
        return Err(
            EnterpriseError::Forbidden("cannot access another user's subscription".into()).into(),
        );
    }
    Ok(Json(sub))
}

/// POST /api/v1/subscriptions/{id}/renew
async fn renew_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let sub = svc.billing.get_subscription(id).await?;
    require_tenant_admin(&ctx, sub.tenant_id)?;
    let renewed = svc.billing.renew_subscription(id).await?;
    audit(
        svc,
        Some(sub.tenant_id),
        &ctx,
        "subscription.renew",
        "subscription",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(renewed))
}

/// POST /api/v1/subscriptions/{id}/cancel
async fn cancel_subscription(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<CancelRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let sub = svc.billing.get_subscription(id).await?;
    if !ctx.is_platform_admin && !ctx.has_scope("admin") && ctx.user_id != sub.user_id {
        return Err(
            EnterpriseError::Forbidden("cannot cancel another user's subscription".into()).into(),
        );
    }
    if ctx.tenant_id != sub.tenant_id && !ctx.is_platform_admin {
        return Err(EnterpriseError::Forbidden("tenant mismatch".into()).into());
    }
    let canceled = svc
        .billing
        .cancel_subscription(id, req.at_period_end)
        .await?;
    audit(
        svc,
        Some(sub.tenant_id),
        &ctx,
        "subscription.cancel",
        "subscription",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(canceled))
}

// ─────────────────────────────────────────────────────────────────────────────
// Statements
// ─────────────────────────────────────────────────────────────────────────────

/// POST /api/v1/admin/statements
async fn generate_statement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<GenerateStatementRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, req.tenant_id)?;
    if let Some(uid) = req.user_id {
        let user = svc.identity.get_user(uid).await?;
        if user.tenant_id != tenant_id {
            return Err(EnterpriseError::Forbidden("user belongs to another tenant".into()).into());
        }
    }
    let statement = svc
        .billing
        .generate_statement(tenant_id, req.user_id, req.period_start, req.period_end)
        .await?;
    audit(
        svc,
        Some(tenant_id),
        &ctx,
        "statement.generate",
        "statement",
        statement.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(statement)))
}

/// GET /api/v1/admin/statements
async fn list_statements(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<PaginationQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(
        svc.store
            .list_statements(tenant_id, query.limit(), query.offset())
            .await?,
    ))
}

/// GET /api/v1/admin/statements/{id}
async fn get_statement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let statement = svc.billing.get_statement(id).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != statement.tenant_id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    if !ctx.is_platform_admin
        && !ctx.has_scope("admin")
        && let Some(uid) = statement.user_id
        && ctx.user_id != Some(uid)
    {
        return Err(
            EnterpriseError::Forbidden("cannot access another user's statement".into()).into(),
        );
    }
    Ok(Json(statement))
}

/// GET /api/v1/admin/statements/{id}/lines
async fn statement_lines(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let statement = svc.billing.get_statement(id).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != statement.tenant_id {
        return Err(EnterpriseError::Forbidden("cannot access another tenant".into()).into());
    }
    Ok(Json(svc.billing.statement_lines(id).await?))
}

async fn transition_statement(
    state: &AppState,
    headers: &HeaderMap,
    id: Uuid,
    action: &str,
) -> ApiResult<mofa_kernel::enterprise::BillingStatement> {
    let svc = services(state)?;
    let ctx = authenticate(state, headers).await?;
    let statement = svc.billing.get_statement(id).await?;
    require_tenant_admin(&ctx, statement.tenant_id)?;
    let updated = match action {
        "issue" => svc.billing.issue_statement(id).await?,
        "pay" => svc.billing.mark_statement_paid(id).await?,
        "void" => svc.billing.void_statement(id).await?,
        _ => {
            return Err(EnterpriseError::InvalidInput(format!(
                "unknown statement action {action}"
            ))
            .into());
        }
    };
    audit(
        svc,
        Some(statement.tenant_id),
        &ctx,
        &format!("statement.{action}"),
        "statement",
        id.to_string(),
        Some(serde_json::json!({ "status": updated.status.as_str() })),
    )
    .await;
    Ok(updated)
}

/// POST /api/v1/admin/statements/{id}/issue
async fn issue_statement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        transition_statement(&state, &headers, id, "issue").await?,
    ))
}

/// POST /api/v1/admin/statements/{id}/pay
async fn pay_statement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        transition_statement(&state, &headers, id, "pay").await?,
    ))
}

/// POST /api/v1/admin/statements/{id}/void
async fn void_statement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
) -> ApiResult<impl IntoResponse> {
    Ok(Json(
        transition_statement(&state, &headers, id, "void").await?,
    ))
}

// ─────────────────────────────────────────────────────────────────────────────
// Recharge / payments
// ─────────────────────────────────────────────────────────────────────────────

/// GET /api/v1/recharge/packages
async fn list_packages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let _ = ctx;
    Ok(Json(svc.recharge.list_packages(true).await?))
}

/// POST /api/v1/recharge/orders
async fn create_recharge_order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateOrderRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, None)?;
    let user_id = if ctx.is_platform_admin || ctx.has_scope("admin") {
        req.user_id.or(ctx.user_id)
    } else {
        if req.user_id.is_some() && req.user_id != ctx.user_id {
            return Err(EnterpriseError::Forbidden(
                "cannot create orders on behalf of another user".into(),
            )
            .into());
        }
        ctx.user_id
    };
    let notify_url = req.notify_url.unwrap_or_default();
    let checkout = svc
        .recharge
        .create_order(
            tenant_id,
            user_id,
            req.package_id,
            req.channel,
            req.idempotency_key,
            notify_url,
        )
        .await?;
    if !checkout.replayed {
        audit(
            svc,
            Some(tenant_id),
            &ctx,
            "recharge_order.create",
            "recharge_order",
            checkout.order.order_no.clone(),
            Some(serde_json::json!({ "amount_minor": checkout.order.amount_minor })),
        )
        .await;
    }
    let response = RechargeOrderResponse {
        order: checkout.order,
        intent: checkout.intent,
        replayed: checkout.replayed,
    };
    Ok((StatusCode::CREATED, Json(response)))
}

/// GET /api/v1/recharge/orders
async fn list_recharge_orders(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<OrdersQuery>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let tenant_id = resolve_tenant(&ctx, query.tenant_id)?;
    let orders = svc
        .recharge
        .list_orders(
            tenant_id,
            query.limit.unwrap_or(100).clamp(1, 1000),
            query.offset.unwrap_or(0).max(0),
        )
        .await?;
    // Non-admin callers only see their own orders.
    let orders = if ctx.is_platform_admin || ctx.has_scope("admin") {
        orders
    } else {
        orders
            .into_iter()
            .filter(|o| ctx.user_id.is_none() || o.user_id == ctx.user_id || o.user_id.is_none())
            .collect()
    };
    Ok(Json(orders))
}

/// GET /api/v1/recharge/orders/{order_no}
async fn get_recharge_order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(order_no): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    let order = svc.recharge.get_order(&order_no).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != order.tenant_id {
        return Err(
            EnterpriseError::Forbidden("cannot access another tenant's order".into()).into(),
        );
    }
    if !ctx.is_platform_admin
        && !ctx.has_scope("admin")
        && let Some(uid) = order.user_id
        && ctx.user_id != Some(uid)
    {
        return Err(EnterpriseError::Forbidden("cannot access another user's order".into()).into());
    }
    Ok(Json(order))
}

/// POST /api/v1/admin/recharge/packages
async fn create_package(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreatePackageRequest>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    let mut package = CreditPackage::new(
        req.name,
        req.currency,
        req.price_minor,
        req.base_microcredits,
        req.bonus_microcredits,
    )?;
    if let Some(enabled) = req.enabled {
        package.enabled = enabled;
    }
    if let Some(sort_order) = req.sort_order {
        package.sort_order = sort_order;
    }
    svc.recharge.create_package(&package).await?;
    audit(
        svc,
        None,
        &ctx,
        "credit_package.create",
        "credit_package",
        package.id.to_string(),
        None,
    )
    .await;
    Ok((StatusCode::CREATED, Json(package)))
}

/// GET /api/v1/admin/recharge/packages
async fn list_all_packages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    Ok(Json(svc.recharge.list_packages(false).await?))
}

/// PUT /api/v1/admin/recharge/packages/{id}
async fn update_package(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(mut package): Json<CreditPackage>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    if package.name.trim().is_empty()
        || package.price_minor <= 0
        || package.base_microcredits <= 0
        || package.bonus_microcredits < 0
    {
        return Err(EnterpriseError::InvalidInput("invalid credit package".into()).into());
    }
    let existing = svc.recharge.get_package(id).await?;
    package.id = id;
    package.created_at = existing.created_at;
    package.updated_at = Utc::now();
    svc.recharge.update_package(&package).await?;
    audit(
        svc,
        None,
        &ctx,
        "credit_package.update",
        "credit_package",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(package))
}

/// POST /api/v1/admin/recharge/orders/{order_no}/refund
async fn refund_order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(order_no): Path<String>,
    Json(req): Json<RefundBody>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let order = svc.recharge.get_order(&order_no).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != order.tenant_id {
        return Err(
            EnterpriseError::Forbidden("cannot refund another tenant's order".into()).into(),
        );
    }
    let refund = svc
        .recharge
        .refund_order(&order_no, req.amount_minor, req.reason)
        .await?;
    audit(
        svc,
        Some(order.tenant_id),
        &ctx,
        "recharge_order.refund",
        "recharge_order",
        order_no.clone(),
        Some(serde_json::json!({ "refund_no": refund.refund_no, "amount_minor": refund.amount_minor })),
    )
    .await;
    Ok(Json(refund))
}

/// POST /api/v1/admin/recharge/orders/{order_no}/reconcile
async fn reconcile_order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(order_no): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let order = svc.recharge.get_order(&order_no).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != order.tenant_id {
        return Err(EnterpriseError::Forbidden("tenant mismatch".into()).into());
    }
    let updated = svc.recharge.reconcile_order(&order_no).await?;
    audit(
        svc,
        Some(order.tenant_id),
        &ctx,
        "recharge_order.reconcile",
        "recharge_order",
        order_no,
        Some(serde_json::json!({ "status": updated.status.as_str() })),
    )
    .await;
    Ok(Json(updated))
}

/// POST /api/v1/admin/recharge/orders/{order_no}/expire
async fn expire_order(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(order_no): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_admin(&ctx)?;
    let order = svc.recharge.get_order(&order_no).await?;
    if !ctx.is_platform_admin && ctx.tenant_id != order.tenant_id {
        return Err(EnterpriseError::Forbidden("tenant mismatch".into()).into());
    }
    let updated = svc.recharge.expire_order(&order_no).await?;
    audit(
        svc,
        Some(order.tenant_id),
        &ctx,
        "recharge_order.expire",
        "recharge_order",
        order_no,
        Some(serde_json::json!({ "status": updated.status.as_str() })),
    )
    .await;
    Ok(Json(updated))
}

/// GET /api/v1/admin/payment/channels
async fn list_channel_settings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    Ok(Json(svc.recharge.list_channel_settings().await?))
}

/// PUT /api/v1/admin/payment/channels
async fn save_channel_setting(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut setting): Json<PaymentChannelSetting>,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let ctx = authenticate(&state, &headers).await?;
    require_platform_admin(&ctx)?;
    setting.id = Uuid::now_v7();
    setting.updated_at = Utc::now();
    svc.recharge.save_channel_setting(&setting).await?;
    audit(
        svc,
        None,
        &ctx,
        "payment_channel.update",
        "payment_channel",
        setting.channel.as_str(),
        None,
    )
    .await;
    Ok(Json(setting))
}

/// POST /api/v1/payments/webhooks/{channel}
///
/// Unauthenticated at the HTTP layer: authenticity is established by the
/// channel implementation verifying the provider signature/encryption.
async fn payment_webhook(
    State(state): State<Arc<AppState>>,
    Path(channel): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult<impl IntoResponse> {
    let svc = services(&state)?;
    let kind = match channel.to_ascii_lowercase().as_str() {
        "alipay" => PaymentChannelKind::Alipay,
        "wechat" | "wechatpay" | "wechat_pay" => PaymentChannelKind::Wechat,
        other => {
            return Err(EnterpriseError::NotFound(format!("payment channel {other}")).into());
        }
    };
    let mut header_map: HashMap<String, String> = HashMap::new();
    for (name, value) in headers.iter() {
        if let Ok(v) = value.to_str() {
            header_map.insert(name.as_str().to_ascii_lowercase(), v.to_string());
        }
    }
    let outcome = svc
        .recharge
        .handle_webhook(kind, &header_map, &body)
        .await?;
    Ok(Json(outcome))
}

// ─────────────────────────────────────────────────────────────────────────────
// Router
// ─────────────────────────────────────────────────────────────────────────────

/// Build the enterprise enterprise billing API router.
///
/// All routes are prefixed with `/api/v1` and expect `Arc<AppState>` as the
/// router state (with `AppState::enterprise` populated).
pub fn enterprise_router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/admin/tenants",
            get(list_tenants).post(create_tenant),
        )
        .route(
            "/api/v1/admin/tenants/:id",
            get(get_tenant).patch(update_tenant),
        )
        .route(
            "/api/v1/admin/tenants/:id/users",
            get(list_users).post(create_user),
        )
        .route(
            "/api/v1/admin/tenants/:id/api-keys",
            get(list_api_keys).post(create_api_key),
        )
        .route("/api/v1/admin/users/:id", get(get_user).patch(update_user))
        .route("/api/v1/admin/api-keys/:id/revoke", post(revoke_api_key))
        .route("/api/v1/admin/audit-logs", get(list_audit_logs))
        .route(
            "/api/v1/admin/pricing/rules",
            get(list_price_rules).post(create_price_rule),
        )
        .route(
            "/api/v1/admin/pricing/rules/:id",
            get(get_price_rule)
                .put(update_price_rule)
                .delete(delete_price_rule),
        )
        .route(
            "/api/v1/admin/pricing/credit-rates",
            get(list_credit_rates).post(create_credit_rate),
        )
        .route(
            "/api/v1/admin/budgets",
            get(list_budgets).post(upsert_budget),
        )
        .route(
            "/api/v1/admin/budgets/:id",
            axum::routing::delete(delete_budget),
        )
        .route("/api/v1/admin/usage", get(list_usage))
        .route("/api/v1/admin/usage/summary", get(usage_summary))
        .route("/api/v1/admin/reports/usage", get(usage_report))
        .route("/api/v1/quotas", get(get_quotas))
        .route("/api/v1/quotas/check", post(check_quota))
        .route("/api/v1/admin/quotas", get(admin_get_quotas))
        .route("/api/v1/credits/balance", get(credit_balance))
        .route("/api/v1/credits/transactions", get(credit_transactions))
        .route("/api/v1/admin/credits/grant", post(grant_credits))
        .route("/api/v1/admin/credits/adjust", post(adjust_credits))
        .route("/api/v1/admin/plans", get(list_plans).post(create_plan))
        .route("/api/v1/admin/plans/:id", get(get_plan).put(update_plan))
        .route(
            "/api/v1/subscriptions",
            get(list_subscriptions).post(create_subscription),
        )
        .route("/api/v1/subscriptions/:id", get(get_subscription))
        .route("/api/v1/subscriptions/:id/renew", post(renew_subscription))
        .route(
            "/api/v1/subscriptions/:id/cancel",
            post(cancel_subscription),
        )
        .route(
            "/api/v1/admin/statements",
            get(list_statements).post(generate_statement),
        )
        .route("/api/v1/admin/statements/:id", get(get_statement))
        .route("/api/v1/admin/statements/:id/lines", get(statement_lines))
        .route("/api/v1/admin/statements/:id/issue", post(issue_statement))
        .route("/api/v1/admin/statements/:id/pay", post(pay_statement))
        .route("/api/v1/admin/statements/:id/void", post(void_statement))
        .route("/api/v1/recharge/packages", get(list_packages))
        .route(
            "/api/v1/recharge/orders",
            get(list_recharge_orders).post(create_recharge_order),
        )
        .route("/api/v1/recharge/orders/:order_no", get(get_recharge_order))
        .route(
            "/api/v1/admin/recharge/packages",
            get(list_all_packages).post(create_package),
        )
        .route(
            "/api/v1/admin/recharge/packages/:id",
            axum::routing::put(update_package),
        )
        .route(
            "/api/v1/admin/recharge/orders/:order_no/refund",
            post(refund_order),
        )
        .route(
            "/api/v1/admin/recharge/orders/:order_no/reconcile",
            post(reconcile_order),
        )
        .route(
            "/api/v1/admin/recharge/orders/:order_no/expire",
            post(expire_order),
        )
        .route(
            "/api/v1/admin/payment/channels",
            get(list_channel_settings).put(save_channel_setting),
        )
        .route("/api/v1/payments/webhooks/:channel", post(payment_webhook))
}
