//! PostgreSQL integration tests for the enterprise billing closed loop.
//!
//! These tests require `MOFA_TEST_DATABASE_URL` pointing at a PostgreSQL
//! database where temporary schemas can be created. Each test runs in its own
//! schema (`mofa_ent_test_*`) and drops it afterwards, so existing tables in
//! the database are never touched. When the variable is not set the tests are
//! skipped.

#![cfg(feature = "enterprise")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use mofa_foundation::enterprise::{
    BillingService, BudgetService, CreditService, IdentityService, PostgresEnterpriseStore,
    PricingService, RechargeService, WebhookOutcome,
};
use mofa_kernel::enterprise::{
    ApplyCreditRequest, BudgetCheck, BudgetPeriod, BudgetRule, BudgetScopeType,
    ChannelPaymentStatus, CreatePaymentRequest, CreditOwnerType, CreditPackage, CreditRate,
    CreditTransaction, Currency, EnterpriseError, EnterpriseResult, EnterpriseStore, LedgerType,
    OrderStatus, PaymentChannel, PaymentChannelError, PaymentChannelKind, PaymentIntent,
    PaymentQueryResult, Plan, PlanPeriod, PriceRule, RefundRequest, RefundResult, RefundStatus,
    StatementStatus, SubscriptionStatus, TenantStatus, TokenSource, TransactionFilter, UsageFilter,
    UsageRecord, UsageStatus, UserRole, UserStatus, VerifiedPaymentEvent,
};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

struct TestDb {
    store: PostgresEnterpriseStore,
    schema: String,
    admin_url: String,
}

impl TestDb {
    async fn setup() -> Option<Self> {
        let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
            return None;
        };
        if url.trim().is_empty() {
            return None;
        }
        let schema = format!("mofa_ent_test_{}", Uuid::now_v7().simple());
        let store = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
            .await
            .expect("connect to test postgres");
        store.run_migrations().await.expect("run migrations");
        Some(Self {
            store,
            schema,
            admin_url: url,
        })
    }

    fn arc(&self) -> Arc<dyn EnterpriseStore> {
        Arc::new(self.store.clone())
    }

    async fn cleanup(self) {
        let pool = self.store.pool().clone();
        pool.close().await;
        if let Ok(admin) = PgPoolOptions::new()
            .max_connections(1)
            .connect(&self.admin_url)
            .await
        {
            let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema))
                .execute(&admin)
                .await;
            admin.close().await;
        }
    }
}

fn sample_usage(
    tenant_id: Uuid,
    user_id: Option<Uuid>,
    request_id: &str,
    total_microcredits: i64,
) -> UsageRecord {
    UsageRecord {
        id: Uuid::now_v7(),
        request_id: request_id.to_string(),
        tenant_id,
        user_id,
        agent_id: Some("agent-1".to_string()),
        session_id: Some("sess-1".to_string()),
        provider: "openai".to_string(),
        model: "gpt-4o".to_string(),
        prompt_tokens: 800,
        completion_tokens: 400,
        cached_tokens: 0,
        reasoning_tokens: 0,
        total_tokens: 1200,
        price_id: None,
        currency: Currency::Cny,
        credit_rate_snapshot: 1_000_000,
        input_microcredits: total_microcredits / 2,
        output_microcredits: total_microcredits - total_microcredits / 2,
        total_microcredits,
        token_source: TokenSource::Provider,
        billing_status: mofa_kernel::enterprise::BillingStatus::Pending,
        status: UsageStatus::Success,
        error_message: None,
        hold_id: None,
        occurred_at: Utc::now(),
    }
}

#[derive(Debug, Clone)]
struct MockState {
    created_orders: Vec<String>,
    closed_orders: Vec<String>,
    query_status: ChannelPaymentStatus,
    query_amount_minor: Option<i64>,
    query_currency: Option<Currency>,
    query_txn_id: Option<String>,
    refund_status: RefundStatus,
    refund_fail: bool,
    refund_seq: u32,
}

impl Default for MockState {
    fn default() -> Self {
        Self {
            created_orders: Vec::new(),
            closed_orders: Vec::new(),
            query_status: ChannelPaymentStatus::Unknown,
            query_amount_minor: None,
            query_currency: None,
            query_txn_id: None,
            refund_status: RefundStatus::Success,
            refund_fail: false,
            refund_seq: 0,
        }
    }
}

#[derive(Clone, Default)]
struct MockChannel {
    state: Arc<Mutex<MockState>>,
}

impl MockChannel {
    fn new() -> Self {
        Self::default()
    }

    fn set_query_paid(&self, amount_minor: i64, txn_id: &str) {
        let mut state = self.state.lock().unwrap();
        state.query_status = ChannelPaymentStatus::Paid;
        state.query_amount_minor = Some(amount_minor);
        state.query_currency = Some(Currency::Cny);
        state.query_txn_id = Some(txn_id.to_string());
    }

    fn set_query_closed(&self) {
        let mut state = self.state.lock().unwrap();
        state.query_status = ChannelPaymentStatus::Closed;
    }

    fn set_refund_status(&self, status: RefundStatus) {
        self.state.lock().unwrap().refund_status = status;
    }

    fn set_refund_fail(&self, fail: bool) {
        self.state.lock().unwrap().refund_fail = fail;
    }
}

#[async_trait]
impl PaymentChannel for MockChannel {
    fn kind(&self) -> PaymentChannelKind {
        PaymentChannelKind::Alipay
    }

    async fn create_payment(
        &self,
        request: &CreatePaymentRequest,
    ) -> Result<PaymentIntent, PaymentChannelError> {
        self.state
            .lock()
            .unwrap()
            .created_orders
            .push(request.order_no.clone());
        Ok(PaymentIntent {
            qr_code: Some(format!("mock://pay/{}", request.order_no)),
            pay_url: None,
            channel_txn_id: None,
            raw: Some(json!({ "order_no": request.order_no })),
        })
    }

    async fn query_payment(
        &self,
        _order_no: &str,
    ) -> Result<PaymentQueryResult, PaymentChannelError> {
        let state = self.state.lock().unwrap().clone();
        Ok(PaymentQueryResult {
            status: state.query_status,
            channel_txn_id: state.query_txn_id,
            amount_minor: state.query_amount_minor,
            currency: state.query_currency,
            raw: None,
        })
    }

    async fn refund(&self, request: &RefundRequest) -> Result<RefundResult, PaymentChannelError> {
        let mut state = self.state.lock().unwrap();
        if state.refund_fail {
            return Err(PaymentChannelError::Channel(
                "mock refund failure".to_string(),
            ));
        }
        state.refund_seq += 1;
        let status = state.refund_status;
        let seq = state.refund_seq;
        Ok(RefundResult {
            channel_refund_id: Some(format!("mock-refund-{seq}")),
            status,
            raw: Some(json!({ "out_refund_no": request.refund_no })),
        })
    }

    async fn close_payment(&self, order_no: &str) -> Result<(), PaymentChannelError> {
        self.state
            .lock()
            .unwrap()
            .closed_orders
            .push(order_no.to_string());
        Ok(())
    }

    fn verify_callback(
        &self,
        _headers: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<VerifiedPaymentEvent, PaymentChannelError> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|e| PaymentChannelError::InvalidCallback(format!("invalid mock body: {e}")))?;
        let currency = value
            .get("currency")
            .and_then(Value::as_str)
            .and_then(Currency::from_code)
            .unwrap_or(Currency::Cny);
        Ok(VerifiedPaymentEvent {
            provider_event_id: value
                .get("event_id")
                .and_then(Value::as_str)
                .unwrap_or("evt")
                .to_string(),
            order_no: value
                .get("order_no")
                .and_then(Value::as_str)
                .ok_or_else(|| PaymentChannelError::InvalidCallback("missing order_no".into()))?
                .to_string(),
            channel_txn_id: value
                .get("txn_id")
                .and_then(Value::as_str)
                .unwrap_or("mock-txn")
                .to_string(),
            amount_minor: value.get("amount").and_then(Value::as_i64).unwrap_or(0),
            currency,
            paid: value.get("paid").and_then(Value::as_bool).unwrap_or(false),
            raw: value,
        })
    }
}

fn mock_webhook(order_no: &str, amount: i64, paid: bool) -> Vec<u8> {
    json!({
        "event_id": "evt-1",
        "order_no": order_no,
        "txn_id": "txn-1",
        "amount": amount,
        "currency": "CNY",
        "paid": paid,
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn identity_pricing_auth_and_tenant_isolation() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let identity = IdentityService::new(store.clone()).with_bootstrap_admin_key("bootstrap-secret");

    // Bootstrap admin authenticates as platform admin with wildcard access.
    let admin_ctx = identity.authenticate("bootstrap-secret").await.unwrap();
    assert!(admin_ctx.is_platform_admin);
    assert_eq!(admin_ctx.tenant_id, Uuid::nil());
    assert!(admin_ctx.has_scope("anything"));
    assert!(identity.authenticate("wrong-secret").await.is_err());
    assert!(identity.authenticate("").await.is_err());

    // Tenant, user and API key lifecycle.
    let tenant = identity
        .create_tenant("Acme Corp", "acme-corp", Currency::Cny)
        .await
        .unwrap();
    assert_eq!(tenant.status, TenantStatus::Active);
    assert!(
        identity
            .create_tenant("Duplicate Slug", "acme-corp", Currency::Cny)
            .await
            .is_err()
    );

    let user = identity
        .create_user(tenant.id, "Alice@Acme.test", "Alice", UserRole::TenantAdmin)
        .await
        .unwrap();
    assert_eq!(user.email, "alice@acme.test");

    let issued = identity
        .create_api_key(
            tenant.id,
            Some(user.id),
            "laptop",
            vec!["chat:write".to_string(), "usage:read".to_string()],
            None,
        )
        .await
        .unwrap();
    assert!(issued.plaintext_key.starts_with("mofa_"));
    assert!(!issued.key.key_hash.contains(&issued.plaintext_key));
    assert_ne!(issued.key.key_hash, issued.plaintext_key);
    assert_eq!(issued.key.key_hash.len(), 64);

    let ctx = identity.authenticate(&issued.plaintext_key).await.unwrap();
    assert_eq!(ctx.tenant_id, tenant.id);
    assert_eq!(ctx.user_id, Some(user.id));
    assert_eq!(ctx.api_key_id, Some(issued.key.id));
    assert!(!ctx.is_platform_admin);
    ctx.require_scope("chat:write").unwrap();
    assert!(ctx.require_scope("admin:all").is_err());
    assert!(identity.authenticate("mofa_deadbeef_wrong").await.is_err());

    // Revocation is immediate and idempotent.
    let revoked = identity
        .revoke_api_key(tenant.id, issued.key.id)
        .await
        .unwrap();
    assert_eq!(
        revoked.status,
        mofa_kernel::enterprise::ApiKeyStatus::Revoked
    );
    assert!(identity.authenticate(&issued.plaintext_key).await.is_err());
    let revoked_again = identity
        .revoke_api_key(tenant.id, issued.key.id)
        .await
        .unwrap();
    assert_eq!(
        revoked_again.status,
        mofa_kernel::enterprise::ApiKeyStatus::Revoked
    );

    // Disabled users cannot authenticate.
    let issued2 = identity
        .create_api_key(
            tenant.id,
            Some(user.id),
            "second",
            vec!["chat:write".into()],
            None,
        )
        .await
        .unwrap();
    let mut disabled = user.clone();
    disabled.status = UserStatus::Disabled;
    identity.update_user(&disabled).await.unwrap();
    assert!(identity.authenticate(&issued2.plaintext_key).await.is_err());
    let mut enabled = user.clone();
    enabled.status = UserStatus::Active;
    identity.update_user(&enabled).await.unwrap();
    assert!(identity.authenticate(&issued2.plaintext_key).await.is_ok());

    // Suspended tenants cannot authenticatenor issue keys.
    let mut suspended = tenant.clone();
    suspended.status = TenantStatus::Suspended;
    identity.update_tenant(&suspended).await.unwrap();
    assert!(identity.authenticate(&issued2.plaintext_key).await.is_err());
    assert!(
        identity
            .create_api_key(tenant.id, None, "blocked", vec![], None)
            .await
            .is_err()
    );
    let mut active = tenant.clone();
    active.status = TenantStatus::Active;
    identity.update_tenant(&active).await.unwrap();

    // Audit logs are append-only and tenant scoped.
    identity
        .audit(
            Some(tenant.id),
            "tenant_admin",
            Some(user.id),
            "api_key.create",
            "api_key",
            &issued.key.id.to_string(),
            None,
            None,
            Some(json!({ "name": "laptop" })),
        )
        .await
        .unwrap();
    let logs = store.list_audit_logs(Some(tenant.id), 10, 0).await.unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].action, "api_key.create");
    let other_logs = store
        .list_audit_logs(Some(Uuid::now_v7()), 10, 0)
        .await
        .unwrap();
    assert!(other_logs.is_empty());

    // Pricing resolution: credit rate + rule precedence/effectivity/filtering.
    let pricing = PricingService::new(store.clone());
    let rate_usd = pricing
        .create_credit_rate(Currency::Usd, 1_000_000)
        .await
        .unwrap();
    assert_eq!(rate_usd.currency, Currency::Usd);
    pricing
        .create_credit_rate(Currency::Cny, 1_000_000)
        .await
        .unwrap();
    assert!(pricing.create_credit_rate(Currency::Cny, 0).await.is_err());
    let now = Utc::now();
    assert_eq!(
        pricing
            .resolve_credit_rate(Currency::Cny, now)
            .await
            .unwrap(),
        1_000_000
    );
    assert_eq!(
        pricing
            .resolve_credit_rate(Currency::Usd, now)
            .await
            .unwrap(),
        1_000_000
    );

    let mut global_prefix = PriceRule::new(
        None,
        "OpenAI",
        "gpt-4*",
        Currency::Cny,
        1_000_000,
        2_000_000,
        0,
    )
    .unwrap();
    global_prefix.effective_from = now - Duration::hours(2);
    pricing.create_price_rule(global_prefix).await.unwrap();

    let mut global_exact = PriceRule::new(
        None,
        "openai",
        "gpt-4o",
        Currency::Cny,
        3_000_000,
        4_000_000,
        0,
    )
    .unwrap();
    global_exact.effective_from = now - Duration::hours(1);
    pricing.create_price_rule(global_exact).await.unwrap();

    // Wrong currency for the tenant is ignored.
    let mut usd_rule = PriceRule::new(
        None,
        "openai",
        "gpt-4o",
        Currency::Usd,
        9_000_000,
        9_000_000,
        0,
    )
    .unwrap();
    usd_rule.effective_from = now - Duration::minutes(10);
    pricing.create_price_rule(usd_rule).await.unwrap();

    // Disabled and expired rules are ignored.
    let mut disabled =
        PriceRule::new(None, "openai", "secret-model", Currency::Cny, 1, 1, 0).unwrap();
    disabled.enabled = false;
    pricing.create_price_rule(disabled).await.unwrap();
    let mut expired = PriceRule::new(None, "openai", "old-model", Currency::Cny, 1, 1, 0).unwrap();
    expired.effective_from = now - Duration::days(2);
    expired.effective_to = Some(now - Duration::days(1));
    pricing.create_price_rule(expired).await.unwrap();

    // No tenant override yet: global exact wins over prefix.
    let resolved = pricing
        .resolve_price(tenant.id, "openai", "gpt-4o", now)
        .await
        .unwrap();
    assert_eq!(resolved.input_price_micros_per_1k, 3_000_000);
    assert_eq!(resolved.currency, Currency::Cny);
    assert_eq!(resolved.microcredits_per_fiat_unit, 1_000_000);
    // Prefix rule covers other models.
    let resolved_prefix = pricing
        .resolve_price(tenant.id, "openai", "gpt-4-turbo", now)
        .await
        .unwrap();
    assert_eq!(resolved_prefix.input_price_micros_per_1k, 1_000_000);
    // Disabled/expired/unknown models are priced with `PriceNotFound`.
    assert!(matches!(
        pricing
            .resolve_price(tenant.id, "openai", "secret-model", now)
            .await,
        Err(EnterpriseError::PriceNotFound { .. })
    ));
    assert!(matches!(
        pricing
            .resolve_price(tenant.id, "openai", "old-model", now)
            .await,
        Err(EnterpriseError::PriceNotFound { .. })
    ));
    assert!(matches!(
        pricing
            .resolve_price(tenant.id, "openai", "gpt-3.5", now)
            .await,
        Err(EnterpriseError::PriceNotFound { .. })
    ));

    // Tenant override beats global rules regardless of specificity.
    let mut override_rule = PriceRule::new(
        Some(tenant.id),
        "openai",
        "gpt-4*",
        Currency::Cny,
        5_000_000,
        6_000_000,
        0,
    )
    .unwrap();
    override_rule.effective_from = now - Duration::minutes(30);
    let stored_override = override_rule.clone();
    pricing.create_price_rule(stored_override).await.unwrap();
    let resolved_override = pricing
        .resolve_price(tenant.id, "openai", "gpt-4o", now)
        .await
        .unwrap();
    assert_eq!(resolved_override.price_id, override_rule.id);
    assert_eq!(resolved_override.input_price_micros_per_1k, 5_000_000);

    // Update/delete lifecycle.
    let mut updated_override = override_rule.clone();
    updated_override.input_price_micros_per_1k = 7_000_000;
    updated_override.updated_at = Utc::now();
    pricing.update_price_rule(&updated_override).await.unwrap();
    let fetched = pricing
        .get_price_rule(override_rule.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.input_price_micros_per_1k, 7_000_000);
    assert!(pricing.delete_price_rule(override_rule.id).await.unwrap());
    assert!(!pricing.delete_price_rule(override_rule.id).await.unwrap());
    let after_delete = pricing
        .resolve_price(tenant.id, "openai", "gpt-4o", now)
        .await
        .unwrap();
    assert_eq!(after_delete.input_price_micros_per_1k, 3_000_000);

    // A tenant using USD picks the USD rule.
    let usd_tenant = identity
        .create_tenant("Globex", "globex", Currency::Usd)
        .await
        .unwrap();
    let usd_resolved = pricing
        .resolve_price(usd_tenant.id, "openai", "gpt-4o", now)
        .await
        .unwrap();
    assert_eq!(usd_resolved.currency, Currency::Usd);
    assert_eq!(usd_resolved.input_price_micros_per_1k, 9_000_000);

    // Exercise a rule created via the constructor with a fresh rate timestamp.
    let newer = CreditRate::new(Currency::Cny, 2_000_000).unwrap();
    store.create_credit_rate(&newer).await.unwrap();
    let rates = pricing
        .list_credit_rates(Some(Currency::Cny))
        .await
        .unwrap();
    assert_eq!(rates.len(), 2);
    let latest_time = Utc::now() + Duration::seconds(1);
    assert_eq!(
        pricing
            .resolve_credit_rate(Currency::Cny, latest_time)
            .await
            .unwrap(),
        2_000_000
    );
    assert_eq!(
        pricing
            .resolve_credit_rate(Currency::Usd, latest_time)
            .await
            .unwrap(),
        1_000_000
    );

    db.cleanup().await;
}

#[tokio::test]
async fn credits_hold_settle_release_expire_and_concurrency() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let identity = IdentityService::new(store.clone());
    let credits = CreditService::new(store.clone());

    let tenant = identity
        .create_tenant("Credits Tenant", "credits-tenant", Currency::Cny)
        .await
        .unwrap();
    let user = identity
        .create_user(tenant.id, "bob@credits.test", "Bob", UserRole::Member)
        .await
        .unwrap();

    // Idempotent grants.
    let grant1 = credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            1_000_000,
            "grant-1",
            Some("admin".into()),
            Some("welcome".into()),
        )
        .await
        .unwrap();
    assert_eq!(grant1.tx_type, LedgerType::Grant);
    assert_eq!(grant1.balance_after_microcredits, 1_000_000);
    let grant1_replay = credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            1_000_000,
            "grant-1",
            Some("admin".into()),
            Some("welcome".into()),
        )
        .await
        .unwrap();
    assert_eq!(grant1_replay.id, grant1.id);
    assert!(matches!(
        credits
            .grant(
                tenant.id,
                CreditOwnerType::Tenant,
                tenant.id,
                999,
                "grant-1",
                None,
                None,
            )
            .await,
        Err(EnterpriseError::IdempotencyConflict(_))
    ));
    let account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.balance_microcredits, 1_000_000);
    assert_eq!(account.reserved_microcredits, 0);

    // Hold is idempotent by request_id.
    let expires = Utc::now() + Duration::minutes(5);
    let hold = credits
        .place_hold(tenant.id, Some(user.id), "req-1", 300_000, expires)
        .await
        .unwrap();
    // UserThenTenant default: the empty user account falls back to the tenant pool.
    assert_eq!(hold.owner_type, CreditOwnerType::Tenant);
    assert_eq!(hold.owner_id, tenant.id);
    let hold_again = credits
        .place_hold(tenant.id, Some(user.id), "req-1", 300_000, expires)
        .await
        .unwrap();
    assert_eq!(hold_again.id, hold.id);
    assert!(matches!(
        credits
            .place_hold(tenant.id, Some(user.id), "req-1", 400_000, expires)
            .await,
        Err(EnterpriseError::IdempotencyConflict(_))
    ));
    let tenant_account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant_account.reserved_microcredits, 300_000);
    assert_eq!(tenant_account.available_microcredits(), 700_000);

    // Settle for actual usage; idempotent on replay.
    let usage = sample_usage(tenant.id, Some(user.id), "usage-1", 250_000);
    let settle_tx = credits
        .settle(hold.id, 250_000, usage.clone())
        .await
        .unwrap();
    assert_eq!(settle_tx.tx_type, LedgerType::Consume);
    assert_eq!(settle_tx.amount_microcredits, -250_000);
    assert_eq!(settle_tx.balance_after_microcredits, 750_000);
    let settle_replay = credits.settle(hold.id, 250_000, usage).await.unwrap();
    assert_eq!(settle_replay.id, settle_tx.id);
    let tenant_account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant_account.balance_microcredits, 750_000);
    assert_eq!(tenant_account.reserved_microcredits, 0);
    let stored_usage = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stored_usage.len(), 1);
    assert_eq!(
        stored_usage[0].billing_status,
        mofa_kernel::enterprise::BillingStatus::Settled
    );
    assert_eq!(stored_usage[0].total_microcredits, 250_000);

    // Concurrent settlement of the same request charges exactly once.
    let hold_c = credits
        .place_hold(tenant.id, Some(user.id), "req-concurrent", 200_000, expires)
        .await
        .unwrap();
    let usage_c = sample_usage(tenant.id, Some(user.id), "usage-concurrent", 150_000);
    let (a, b) = tokio::join!(
        credits.settle(hold_c.id, 150_000, usage_c.clone()),
        credits.settle(hold_c.id, 150_000, usage_c)
    );
    let ta = a.unwrap();
    let tb = b.unwrap();
    assert_eq!(ta.id, tb.id);
    let tenant_account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant_account.balance_microcredits, 600_000);
    assert_eq!(tenant_account.reserved_microcredits, 0);

    // Release frees reserved funds without charging.
    let hold_r = credits
        .place_hold(tenant.id, Some(user.id), "req-release", 100_000, expires)
        .await
        .unwrap();
    let released = credits
        .release(hold_r.id, "user cancelled")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        released.status,
        mofa_kernel::enterprise::HoldStatus::Released
    );
    let released_again = credits.release(hold_r.id, "again").await.unwrap().unwrap();
    assert_eq!(
        released_again.status,
        mofa_kernel::enterprise::HoldStatus::Released
    );
    let account_now = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account_now.balance_microcredits, 600_000);
    assert_eq!(account_now.reserved_microcredits, 0);

    // Failed call releases the hold and records usage as released.
    let hold_f = credits
        .place_hold(tenant.id, Some(user.id), "req-fail", 50_000, expires)
        .await
        .unwrap();
    let mut failed_usage = sample_usage(tenant.id, Some(user.id), "usage-failed", 0);
    failed_usage.status = UsageStatus::Failed;
    credits
        .fail_call(Some(hold_f.id), failed_usage, "upstream timeout")
        .await
        .unwrap();
    let failed_stored = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            status: Some(UsageStatus::Failed),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(failed_stored.len(), 1);
    assert_eq!(
        failed_stored[0].billing_status,
        mofa_kernel::enterprise::BillingStatus::Released
    );
    assert_eq!(
        failed_stored[0].error_message.as_deref(),
        Some("upstream timeout")
    );
    let account_now = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account_now.reserved_microcredits, 0);
    // Attempting to fail an already settled hold never overwrites usage.
    credits
        .fail_call(
            Some(hold_c.id),
            sample_usage(tenant.id, Some(user.id), "usage-after-settle", 0),
            "late failure",
        )
        .await
        .unwrap();
    let after_settle_usage = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            from: None,
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        after_settle_usage
            .iter()
            .all(|u| u.request_id != "usage-after-settle")
    );

    // Expired holds are released by the reaper.
    let hold_e = credits
        .place_hold(
            tenant.id,
            Some(user.id),
            "req-expire",
            100_000,
            Utc::now() - Duration::seconds(1),
        )
        .await
        .unwrap();
    let expired_count = credits.expire_holds(Utc::now()).await.unwrap();
    assert!(expired_count >= 1);
    let expired_hold = store.get_hold(hold_e.id).await.unwrap().unwrap();
    assert_eq!(
        expired_hold.status,
        mofa_kernel::enterprise::HoldStatus::Expired
    );
    let account_now = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account_now.reserved_microcredits, 0);

    // Shortfall: settlement charges what is available and records the shortfall.
    let hold_s = credits
        .place_hold(tenant.id, Some(user.id), "req-shortfall", 500_000, expires)
        .await
        .unwrap();
    let shortfall_usage = sample_usage(tenant.id, Some(user.id), "usage-shortfall", 900_000);
    credits
        .settle(hold_s.id, 900_000, shortfall_usage)
        .await
        .unwrap();
    let shortfall_stored = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            billing_status: Some(mofa_kernel::enterprise::BillingStatus::Shortfall),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(shortfall_stored.len(), 1);
    let account_now = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account_now.balance_microcredits, 0);
    assert_eq!(account_now.reserved_microcredits, 0);

    // Insufficient credits are rejected.
    assert!(matches!(
        credits
            .place_hold(tenant.id, Some(user.id), "req-nsf", 1, expires)
            .await,
        Err(EnterpriseError::InsufficientCredits { .. })
    ));

    // Concurrent holds cannot over-reserve the pool.
    let pool_tenant = identity
        .create_tenant("Pool Tenant", "pool-tenant", Currency::Cny)
        .await
        .unwrap();
    credits
        .grant(
            pool_tenant.id,
            CreditOwnerType::Tenant,
            pool_tenant.id,
            1_000_000,
            "pool-grant",
            None,
            None,
        )
        .await
        .unwrap();
    let mut handles = Vec::new();
    for i in 0..10 {
        let store_clone = db.store.clone();
        let credits_worker = CreditService::new(Arc::new(store_clone));
        let tenant_id = pool_tenant.id;
        let expires = Utc::now() + Duration::minutes(5);
        handles.push(tokio::spawn(async move {
            credits_worker
                .place_hold(
                    tenant_id,
                    None,
                    format!("concurrent-hold-{i}"),
                    300_000,
                    expires,
                )
                .await
        }));
    }
    let mut succeeded = 0;
    let mut insufficient = 0;
    let mut hold_ids = Vec::new();
    for handle in handles {
        match handle.await.unwrap() {
            Ok(hold) => {
                succeeded += 1;
                hold_ids.push(hold.id);
            }
            Err(EnterpriseError::InsufficientCredits { .. }) => insufficient += 1,
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert_eq!(succeeded, 3, "only three 300k holds fit in 1M");
    assert_eq!(insufficient, 7);
    let pool_account = credits
        .get_account(CreditOwnerType::Tenant, pool_tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pool_account.reserved_microcredits, 900_000);
    for id in hold_ids {
        credits.release(id, "cleanup").await.unwrap();
    }
    let pool_account = credits
        .get_account(CreditOwnerType::Tenant, pool_tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pool_account.reserved_microcredits, 0);

    // Billing mode selects the user or tenant pool account.
    let mode_tenant = identity
        .create_tenant("Mode Tenant", "mode-tenant", Currency::Cny)
        .await
        .unwrap();
    let mode_user = identity
        .create_user(mode_tenant.id, "carol@mode.test", "Carol", UserRole::Member)
        .await
        .unwrap();
    credits
        .grant(
            mode_tenant.id,
            CreditOwnerType::Tenant,
            mode_tenant.id,
            1_000_000,
            "mode-tenant-grant",
            None,
            None,
        )
        .await
        .unwrap();
    // Default UserThenTenant: empty user account falls back to tenant pool.
    let fallback_hold = credits
        .place_hold(
            mode_tenant.id,
            Some(mode_user.id),
            "mode-req-1",
            100_000,
            expires,
        )
        .await
        .unwrap();
    assert_eq!(fallback_hold.owner_type, CreditOwnerType::Tenant);
    assert_eq!(fallback_hold.owner_id, mode_tenant.id);
    // Once the user account has funds it is charged first.
    credits
        .grant(
            mode_tenant.id,
            CreditOwnerType::User,
            mode_user.id,
            500_000,
            "mode-user-grant",
            None,
            None,
        )
        .await
        .unwrap();
    let user_hold = credits
        .place_hold(
            mode_tenant.id,
            Some(mode_user.id),
            "mode-req-2",
            100_000,
            expires,
        )
        .await
        .unwrap();
    assert_eq!(user_hold.owner_type, CreditOwnerType::User);
    assert_eq!(user_hold.owner_id, mode_user.id);

    // TenantPool always uses the pool even with a user id.
    let mut pool_mode = mode_tenant.clone();
    pool_mode.billing_mode = mofa_kernel::enterprise::BillingMode::TenantPool;
    pool_mode.updated_at = Utc::now();
    identity.update_tenant(&pool_mode).await.unwrap();
    let pool_hold = credits
        .place_hold(
            mode_tenant.id,
            Some(mode_user.id),
            "mode-req-3",
            100_000,
            expires,
        )
        .await
        .unwrap();
    assert_eq!(pool_hold.owner_type, CreditOwnerType::Tenant);

    // UserPrepaid requires a user-scoped key and never touches the pool.
    let mut prepaid = mode_tenant.clone();
    prepaid.billing_mode = mofa_kernel::enterprise::BillingMode::UserPrepaid;
    prepaid.updated_at = Utc::now();
    identity.update_tenant(&prepaid).await.unwrap();
    assert!(matches!(
        credits
            .place_hold(mode_tenant.id, None, "mode-req-4", 100_000, expires)
            .await,
        Err(EnterpriseError::InvalidInput(_))
    ));
    let prepaid_hold = credits
        .place_hold(
            mode_tenant.id,
            Some(mode_user.id),
            "mode-req-5",
            100_000,
            expires,
        )
        .await
        .unwrap();
    assert_eq!(prepaid_hold.owner_type, CreditOwnerType::User);

    // Direct ledger adjustments and transaction queries.
    let adjust = credits
        .adjust(
            mode_tenant.id,
            CreditOwnerType::Tenant,
            mode_tenant.id,
            -50_000,
            "adjust-1",
            Some("admin".into()),
            Some("correction".into()),
        )
        .await
        .unwrap();
    assert_eq!(adjust.amount_microcredits, -50_000);
    assert_eq!(adjust.tx_type, LedgerType::Adjust);
    assert!(
        credits
            .adjust(
                mode_tenant.id,
                CreditOwnerType::Tenant,
                mode_tenant.id,
                0,
                "adjust-0",
                None,
                None
            )
            .await
            .is_err()
    );
    let fetched = credits
        .get_transaction_by_key("adjust-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.id, adjust.id);
    let txs = credits
        .list_transactions(&TransactionFilter {
            tenant_id: Some(mode_tenant.id),
            owner_type: Some(CreditOwnerType::Tenant),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(txs.iter().all(|t| t.tenant_id == mode_tenant.id));
    assert!(txs.len() >= 2);

    // Usage totals and grouped reporting.
    let (total_credits, total_tokens) = store
        .usage_totals_since(
            Some(tenant.id),
            None,
            None,
            None,
            Utc::now() - Duration::hours(1),
        )
        .await
        .unwrap();
    assert!(total_credits >= 250_000 + 150_000);
    assert!(total_tokens >= 2400);
    let summary = store
        .summarize_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(summary.total_calls >= 3);
    assert!(summary.total_tokens >= 2400);
    let grouped = store
        .usage_by_group(
            &UsageFilter {
                tenant_id: Some(tenant.id),
                ..Default::default()
            },
            mofa_kernel::enterprise::UsageGroupBy::Model,
        )
        .await
        .unwrap();
    assert_eq!(grouped.len(), 1);
    assert_eq!(grouped[0].key, "gpt-4o");

    db.cleanup().await;
}

#[tokio::test]
async fn budgets_plans_subscriptions_and_statements() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let identity = IdentityService::new(store.clone());
    let credits = CreditService::new(store.clone());
    let budgets = BudgetService::new(store.clone());
    let billing = BillingService::new(store.clone());

    let tenant = identity
        .create_tenant("Billing Tenant", "billing-tenant", Currency::Cny)
        .await
        .unwrap();
    let user = identity
        .create_user(
            tenant.id,
            "dave@billing.test",
            "Dave",
            UserRole::TenantAdmin,
        )
        .await
        .unwrap();
    pricing_setup(&store).await;

    // Grant base credits and record usage through holds.
    credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            2_000_000,
            "billing-grant",
            Some("admin".into()),
            None,
        )
        .await
        .unwrap();
    let expires = Utc::now() + Duration::minutes(5);
    let hold = credits
        .place_hold(tenant.id, None, "budget-usage-hold", 300_000, expires)
        .await
        .unwrap();
    credits
        .settle(
            hold.id,
            300_000,
            sample_usage(tenant.id, Some(user.id), "budget-usage-1", 300_000),
        )
        .await
        .unwrap();

    // Budgets: upsert updates in place, limits trigger BudgetExceeded.
    let mut daily = BudgetRule::new(
        tenant.id,
        BudgetScopeType::Tenant,
        tenant.id.to_string(),
        BudgetPeriod::Daily,
        Some(400_000),
        None,
    )
    .unwrap();
    budgets.upsert_budget(&daily).await.unwrap();
    daily.max_microcredits = Some(450_000);
    daily.updated_at = Utc::now();
    budgets.upsert_budget(&daily).await.unwrap();
    assert_eq!(budgets.list_budgets(tenant.id).await.unwrap().len(), 1);

    let base_check = BudgetCheck {
        tenant_id: tenant.id,
        user_id: Some(user.id),
        agent_id: Some("agent-1".to_string()),
        session_id: Some("sess-1".to_string()),
        requested_microcredits: 0,
        requested_tokens: 0,
        now: Utc::now(),
    };
    budgets.check_budget(&base_check).await.unwrap();
    budgets
        .check_budget(&BudgetCheck {
            requested_microcredits: 100_000,
            requested_tokens: 0,
            ..base_check.clone()
        })
        .await
        .unwrap();
    let exceeded = budgets
        .check_budget(&BudgetCheck {
            requested_microcredits: 200_000,
            requested_tokens: 0,
            ..base_check.clone()
        })
        .await;
    assert!(matches!(exceeded, Err(EnterpriseError::BudgetExceeded(_))));

    // Agent session token budget.
    let agent_budget = BudgetRule::new(
        tenant.id,
        BudgetScopeType::Agent,
        "agent-1",
        BudgetPeriod::Session,
        None,
        Some(1_500),
    )
    .unwrap();
    budgets.upsert_budget(&agent_budget).await.unwrap();
    budgets
        .check_budget(&BudgetCheck {
            requested_microcredits: 0,
            requested_tokens: 200,
            ..base_check.clone()
        })
        .await
        .unwrap();
    let token_exceeded = budgets
        .check_budget(&BudgetCheck {
            requested_microcredits: 0,
            requested_tokens: 400,
            ..base_check.clone()
        })
        .await;
    assert!(matches!(
        token_exceeded,
        Err(EnterpriseError::BudgetExceeded(_))
    ));
    // Other agents are unaffected.
    budgets
        .check_budget(&BudgetCheck {
            agent_id: Some("agent-2".to_string()),
            requested_microcredits: 0,
            requested_tokens: 10_000,
            ..base_check.clone()
        })
        .await
        .unwrap();
    // Disabled budgets are ignored and can be deleted.
    let mut disabled_daily = daily.clone();
    disabled_daily.enabled = false;
    budgets.upsert_budget(&disabled_daily).await.unwrap();
    budgets
        .check_budget(&BudgetCheck {
            requested_microcredits: 10_000_000,
            requested_tokens: 0,
            ..base_check.clone()
        })
        .await
        .unwrap();
    assert!(budgets.delete_budget(agent_budget.id).await.unwrap());
    assert!(!budgets.delete_budget(agent_budget.id).await.unwrap());
    // Re-enable the daily budget so statements are evaluated under a limit later.
    budgets.upsert_budget(&daily).await.unwrap();

    // Plan creation and validation.
    assert!(
        Plan::new(
            "starter",
            "Starter",
            -1,
            Currency::Cny,
            PlanPeriod::Monthly,
            100_000,
            true
        )
        .is_err()
    );
    let plan = Plan::new(
        "starter",
        "Starter",
        2_900,
        Currency::Cny,
        PlanPeriod::Monthly,
        100_000,
        true,
    )
    .unwrap();
    billing.create_plan(plan.clone()).await.unwrap();
    assert_eq!(billing.list_plans().await.unwrap().len(), 1);
    assert!(store.get_plan_by_code("starter").await.unwrap().is_some());

    // Currency mismatch is rejected.
    let usd_tenant = identity
        .create_tenant("USD Tenant", "usd-tenant", Currency::Usd)
        .await
        .unwrap();
    assert!(matches!(
        billing
            .subscribe(usd_tenant.id, None, "starter", true)
            .await,
        Err(EnterpriseError::InvalidInput(_))
    ));
    assert!(matches!(
        billing.subscribe(tenant.id, None, "missing", true).await,
        Err(EnterpriseError::NotFound(_))
    ));

    // Subscribe grants included credits; duplicate active subscription fails.
    let subscription = billing
        .subscribe(tenant.id, None, "starter", true)
        .await
        .unwrap();
    assert_eq!(subscription.status, SubscriptionStatus::Active);
    assert_eq!(subscription.user_id, None);
    assert!(subscription.current_period_end > subscription.current_period_start);
    assert!(matches!(
        billing.subscribe(tenant.id, None, "starter", true).await,
        Err(EnterpriseError::AlreadyExists(_))
    ));
    let account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.balance_microcredits, 2_000_000 - 300_000 + 100_000);
    assert_eq!(
        billing
            .current_subscription(tenant.id, None)
            .await
            .unwrap()
            .unwrap()
            .id,
        subscription.id
    );

    // Renewal advances the period and grants again.
    let renewed = billing.renew_subscription(subscription.id).await.unwrap();
    assert_eq!(
        renewed.current_period_start,
        subscription.current_period_end
    );
    assert!(renewed.current_period_end > renewed.current_period_start);
    let account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.balance_microcredits, 2_000_000 - 300_000 + 200_000);

    // Statement generation computes balances, overage and invoice lines.
    let now = Utc::now();
    let statement = billing
        .generate_statement(
            tenant.id,
            None,
            now - Duration::minutes(5),
            now + Duration::minutes(5),
        )
        .await
        .unwrap();
    assert_eq!(statement.status, StatementStatus::Draft);
    assert_eq!(statement.currency, Currency::Cny);
    assert_eq!(statement.opening_microcredits, 0);
    assert_eq!(statement.granted_microcredits, 2_200_000);
    assert_eq!(statement.consumed_microcredits, 300_000);
    assert_eq!(statement.closing_microcredits, 1_900_000);
    // 200_000 overage microcredits at 1 CNY = 1_000_000 microcredits -> 0.20 CNY.
    assert_eq!(statement.overage_amount_minor, 20);
    let lines = billing.statement_lines(statement.id).await.unwrap();
    assert!(lines.iter().any(|l| l.line_type == "usage"));
    assert!(lines.iter().any(|l| l.line_type == "subscription"));
    assert_eq!(
        store
            .get_statement_by_no(&statement.statement_no)
            .await
            .unwrap()
            .unwrap()
            .id,
        statement.id
    );

    // State machine: draft -> issued -> paid.
    let issued = billing.issue_statement(statement.id).await.unwrap();
    assert_eq!(issued.status, StatementStatus::Issued);
    assert!(issued.issued_at.is_some());
    assert!(issued.due_at.is_some());
    assert!(billing.issue_statement(statement.id).await.is_err());
    let paid = billing.mark_statement_paid(statement.id).await.unwrap();
    assert_eq!(paid.status, StatementStatus::Paid);
    assert!(paid.paid_at.is_some());
    assert!(billing.mark_statement_paid(statement.id).await.is_err());
    assert!(billing.void_statement(statement.id).await.is_err());

    // A draft statement can be voided; a voided statement cannot be issued.
    let draft2 = billing
        .generate_statement(
            tenant.id,
            None,
            now - Duration::minutes(5),
            now + Duration::minutes(5),
        )
        .await
        .unwrap();
    let voided = billing.void_statement(draft2.id).await.unwrap();
    assert_eq!(voided.status, StatementStatus::Void);
    assert!(voided.voided_at.is_some());
    assert!(billing.issue_statement(draft2.id).await.is_err());

    // A future period carries the balance as opening and is reachable by pagination.
    let future = billing
        .generate_statement(
            tenant.id,
            None,
            now + Duration::hours(1),
            now + Duration::hours(2),
        )
        .await
        .unwrap();
    assert_eq!(future.opening_microcredits, 1_900_000);
    assert_eq!(future.closing_microcredits, 1_900_000);
    assert_eq!(future.consumed_microcredits, 0);

    let listed = billing.list_statements(tenant.id, 1, 1).await.unwrap();
    assert_eq!(listed.len(), 1);
    let all = billing.list_statements(tenant.id, 10, 0).await.unwrap();
    assert_eq!(all.len(), 3);
    // Tenant isolation.
    assert!(
        billing
            .list_statements(usd_tenant.id, 10, 0)
            .await
            .unwrap()
            .is_empty()
    );

    // Canceling via auto_renew keeps active; immediate cancel ends it.
    let mut auto_cancel = billing.cancel_subscription(renewed.id, true).await.unwrap();
    assert_eq!(auto_cancel.status, SubscriptionStatus::Active);
    assert!(!auto_cancel.auto_renew);
    auto_cancel = billing
        .cancel_subscription(renewed.id, false)
        .await
        .unwrap();
    assert_eq!(auto_cancel.status, SubscriptionStatus::Canceled);
    // Canceled subscriptions cannot be renewed, and a new one may be created.
    assert!(billing.renew_subscription(renewed.id).await.is_err());
    let second_sub = billing
        .subscribe(tenant.id, None, "starter", false)
        .await
        .unwrap();
    assert_ne!(second_sub.id, renewed.id);

    // Plan update and disable behaviour.
    let mut updated_plan = plan.clone();
    updated_plan.name = "Starter Plus".to_string();
    updated_plan.enabled = false;
    updated_plan.updated_at = Utc::now();
    billing.update_plan(&updated_plan).await.unwrap();
    let fetched_plan = billing.get_plan(plan.id).await.unwrap();
    assert_eq!(fetched_plan.name, "Starter Plus");
    assert!(!fetched_plan.enabled);
    let other_tenant = identity
        .create_tenant("Other Tenant", "other-tenant", Currency::Cny)
        .await
        .unwrap();
    assert!(matches!(
        billing
            .subscribe(other_tenant.id, None, "starter", false)
            .await,
        Err(EnterpriseError::InvalidInput(_))
    ));

    db.cleanup().await;
}

async fn pricing_setup(store: &Arc<dyn EnterpriseStore>) {
    let pricing = PricingService::new(store.clone());
    pricing
        .create_credit_rate(Currency::Cny, 1_000_000)
        .await
        .unwrap();
    let mut rule = PriceRule::new(
        None,
        "openai",
        "gpt-4o",
        Currency::Cny,
        5_000_000,
        10_000_000,
        0,
    )
    .unwrap();
    rule.effective_from = Utc::now() - Duration::hours(1);
    pricing.create_price_rule(rule).await.unwrap();
}

#[tokio::test]
async fn recharge_orders_webhooks_refunds_reconcile_and_isolation() {
    let Some(db) = TestDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let identity = IdentityService::new(store.clone());
    let credits = CreditService::new(store.clone());
    let mock = MockChannel::new();
    let recharge = RechargeService::new(store.clone()).with_channel(Arc::new(mock.clone()));

    let tenant = identity
        .create_tenant("Recharge Tenant", "recharge-tenant", Currency::Cny)
        .await
        .unwrap();
    let user = identity
        .create_user(tenant.id, "erin@recharge.test", "Erin", UserRole::Member)
        .await
        .unwrap();
    let tenant_b = identity
        .create_tenant("Other Recharge", "other-recharge", Currency::Cny)
        .await
        .unwrap();

    // Package validation and lifecycle.
    let mut package =
        CreditPackage::new("Starter Pack", Currency::Cny, 1_000, 1_000_000, 100_000).unwrap();
    package.sort_order = 1;
    recharge.create_package(&package).await.unwrap();
    assert_eq!(recharge.list_packages(true).await.unwrap().len(), 1);
    assert!(
        recharge
            .create_package(&CreditPackage {
                name: "bad".into(),
                price_minor: 0,
                ..package.clone()
            })
            .await
            .is_err()
    );

    // Order creation is idempotent on the client key.
    let checkout = recharge
        .create_order(
            tenant.id,
            Some(user.id),
            package.id,
            PaymentChannelKind::Alipay,
            Some("idem-order-1".to_string()),
            "https://merchant.example/webhooks/alipay",
        )
        .await
        .unwrap();
    assert!(!checkout.replayed);
    let order_no = checkout.order.order_no.clone();
    assert_eq!(checkout.order.status, OrderStatus::Pending);
    assert_eq!(checkout.order.amount_minor, 1_000);
    assert_eq!(checkout.order.total_microcredits(), 1_100_000);
    let expected_qr = format!("mock://pay/{order_no}");
    assert_eq!(
        checkout.order.qr_code.as_deref(),
        Some(expected_qr.as_str())
    );
    assert!(checkout.intent.is_some());
    assert_eq!(mock.state.lock().unwrap().created_orders.len(), 1);

    let replay = recharge
        .create_order(
            tenant.id,
            Some(user.id),
            package.id,
            PaymentChannelKind::Alipay,
            Some("idem-order-1".to_string()),
            "https://merchant.example/webhooks/alipay",
        )
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.order.order_no, order_no);
    assert!(replay.intent.is_none());
    assert_eq!(mock.state.lock().unwrap().created_orders.len(), 1);

    // Key reuse by another tenant conflicts.
    assert!(matches!(
        recharge
            .create_order(
                tenant_b.id,
                None,
                package.id,
                PaymentChannelKind::Alipay,
                Some("idem-order-1".to_string()),
                "",
            )
            .await,
        Err(EnterpriseError::IdempotencyConflict(_))
    ));

    // Unknown channel fails cleanly.
    let other_package_tenant = identity
        .create_tenant("USD Recharge", "usd-recharge", Currency::Usd)
        .await
        .unwrap();
    assert!(matches!(
        recharge
            .create_order(
                other_package_tenant.id,
                None,
                package.id,
                PaymentChannelKind::Alipay,
                None,
                "",
            )
            .await,
        Err(EnterpriseError::InvalidInput(_))
    ));

    // Webhook processing credits the user account exactly once.
    let body = mock_webhook(&order_no, 1_000, true);
    let outcome = recharge
        .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &body)
        .await
        .unwrap();
    match outcome {
        WebhookOutcome::Processed {
            order,
            duplicate_payment,
        } => {
            assert_eq!(order.status, OrderStatus::Paid);
            assert!(!duplicate_payment);
            assert!(order.paid_at.is_some());
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
    let user_account = credits
        .get_account(CreditOwnerType::User, user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_account.balance_microcredits, 1_100_000);
    let topup_tx = credits
        .get_transaction_by_key(&format!("recharge:{order_no}"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(topup_tx.tx_type, LedgerType::Topup);
    assert_eq!(topup_tx.amount_microcredits, 1_100_000);
    assert_eq!(topup_tx.owner_type, CreditOwnerType::User);

    // Identical webhook replay is deduplicated.
    let replay_outcome = recharge
        .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &body)
        .await
        .unwrap();
    assert!(matches!(replay_outcome, WebhookOutcome::Duplicate { .. }));
    let user_account = credits
        .get_account(CreditOwnerType::User, user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_account.balance_microcredits, 1_100_000);

    // A different event id for the same paid order still does not double-credit.
    let body_other_event = json!({
        "event_id": "evt-2",
        "order_no": order_no,
        "txn_id": "txn-1",
        "amount": 1_000,
        "currency": "CNY",
        "paid": true,
    })
    .to_string()
    .into_bytes();
    let second_outcome = recharge
        .handle_webhook(
            PaymentChannelKind::Alipay,
            &HashMap::new(),
            &body_other_event,
        )
        .await
        .unwrap();
    match second_outcome {
        WebhookOutcome::Processed {
            duplicate_payment, ..
        } => assert!(duplicate_payment),
        other => panic!("unexpected outcome: {other:?}"),
    }
    let user_account = credits
        .get_account(CreditOwnerType::User, user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_account.balance_microcredits, 1_100_000);

    // Amount mismatch is rejected without changing state.
    let bad_amount = json!({
        "event_id": "evt-wrong-amount",
        "order_no": order_no,
        "txn_id": "txn-1",
        "amount": 999,
        "currency": "CNY",
        "paid": true,
    })
    .to_string()
    .into_bytes();
    assert!(matches!(
        recharge
            .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &bad_amount)
            .await,
        Err(EnterpriseError::InvalidInput(_))
    ));

    // A non-payment notification is verified and ignored.
    let pending_body = json!({
        "event_id": "evt-not-paid",
        "order_no": order_no,
        "txn_id": "txn-1",
        "amount": 1_000,
        "currency": "CNY",
        "paid": false,
    })
    .to_string()
    .into_bytes();
    let ignored = recharge
        .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &pending_body)
        .await
        .unwrap();
    assert!(matches!(ignored, WebhookOutcome::Ignored { .. }));

    // Reconcile a pending order via channel query.
    let order2 = recharge
        .create_order(
            tenant.id,
            None,
            package.id,
            PaymentChannelKind::Alipay,
            None,
            "",
        )
        .await
        .unwrap()
        .order;
    mock.set_query_paid(1_000, "mock-query-txn-1");
    let reconciled = recharge.reconcile_order(&order2.order_no).await.unwrap();
    assert_eq!(reconciled.status, OrderStatus::Paid);
    assert_eq!(
        reconciled.channel_txn_id.as_deref(),
        Some("mock-query-txn-1")
    );
    let tenant_account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant_account.balance_microcredits, 1_100_000);
    // Reconciling again is a no-op.
    let reconciled_again = recharge.reconcile_order(&order2.order_no).await.unwrap();
    assert_eq!(reconciled_again.status, OrderStatus::Paid);
    let tenant_account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tenant_account.balance_microcredits, 1_100_000);

    // Reconcile closed order marks it expired.
    let order3 = recharge
        .create_order(
            tenant.id,
            None,
            package.id,
            PaymentChannelKind::Alipay,
            None,
            "",
        )
        .await
        .unwrap()
        .order;
    mock.set_query_closed();
    let closed = recharge.reconcile_order(&order3.order_no).await.unwrap();
    assert_eq!(closed.status, OrderStatus::Expired);

    // Expire an order locally and close it at the channel.
    let order4 = recharge
        .create_order(
            tenant.id,
            None,
            package.id,
            PaymentChannelKind::Alipay,
            None,
            "",
        )
        .await
        .unwrap()
        .order;
    let mut expiring = order4.clone();
    expiring.expires_at = Utc::now() - Duration::seconds(1);
    expiring.updated_at = Utc::now();
    store.update_recharge_order(&expiring).await.unwrap();
    let expired = recharge.expire_order(&order4.order_no).await.unwrap();
    assert_eq!(expired.status, OrderStatus::Expired);
    assert!(
        mock.state
            .lock()
            .unwrap()
            .closed_orders
            .iter()
            .any(|o| o == &order4.order_no)
    );

    // Partial and remaining refunds reverse credits proportionally.
    let partial = recharge
        .refund_order(&order_no, Some(400), Some("partial".to_string()))
        .await
        .unwrap();
    assert_eq!(partial.status, RefundStatus::Success);
    assert_eq!(partial.amount_minor, 400);
    assert_eq!(partial.microcredits_to_reverse, 440_000);
    assert_eq!(partial.channel_refund_id.as_deref(), Some("mock-refund-1"));
    assert_eq!(
        recharge.get_order(&order_no).await.unwrap().status,
        OrderStatus::Paid
    );
    let user_account = credits
        .get_account(CreditOwnerType::User, user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_account.balance_microcredits, 1_100_000 - 440_000);

    // Over-refund is rejected.
    assert!(matches!(
        recharge.refund_order(&order_no, Some(601), None).await,
        Err(EnterpriseError::InvalidInput(_))
    ));
    // Channel failure restores the order to paid.
    mock.set_refund_fail(true);
    assert!(matches!(
        recharge.refund_order(&order_no, None, None).await,
        Err(EnterpriseError::Payment(_))
    ));
    assert_eq!(
        recharge.get_order(&order_no).await.unwrap().status,
        OrderStatus::Paid
    );
    mock.set_refund_fail(false);
    let rest = recharge
        .refund_order(&order_no, None, Some("remaining".to_string()))
        .await
        .unwrap();
    assert_eq!(rest.status, RefundStatus::Success);
    assert_eq!(rest.amount_minor, 600);
    assert_eq!(rest.microcredits_to_reverse, 660_000);
    assert_eq!(
        recharge.get_order(&order_no).await.unwrap().status,
        OrderStatus::Refunded
    );
    let user_account = credits
        .get_account(CreditOwnerType::User, user.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user_account.balance_microcredits, 0);
    let refunds = recharge.list_refunds(&order_no).await.unwrap();
    assert_eq!(refunds.len(), 3, "includes the failed refund attempt");
    assert_eq!(
        refunds
            .iter()
            .filter(|r| r.status == RefundStatus::Success)
            .count(),
        2
    );
    assert_eq!(
        refunds
            .iter()
            .filter(|r| r.status == RefundStatus::Failed)
            .count(),
        1
    );
    assert!(matches!(
        recharge.refund_order(&order_no, None, None).await,
        Err(EnterpriseError::InvalidInput(_))
    ));

    // Webhook after refund is rejected.
    let after_refund = json!({
        "event_id": "evt-after-refund",
        "order_no": order_no,
        "txn_id": "txn-1",
        "amount": 1_000,
        "currency": "CNY",
        "paid": true,
    })
    .to_string()
    .into_bytes();
    assert!(
        recharge
            .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &after_refund)
            .await
            .is_err()
    );

    // Pending refunds keep the order refunding.
    let order_a = recharge
        .create_order(
            tenant.id,
            None,
            package.id,
            PaymentChannelKind::Alipay,
            None,
            "",
        )
        .await
        .unwrap()
        .order;
    let paid_a = recharges_mark_paid(&recharge, &order_a.order_no, 1_000).await;
    assert_eq!(paid_a.status, OrderStatus::Paid);
    mock.set_refund_status(RefundStatus::Pending);
    let pending_refund = recharge
        .refund_order(&order_a.order_no, None, None)
        .await
        .unwrap();
    assert_eq!(pending_refund.status, RefundStatus::Pending);
    assert_eq!(
        recharge.get_order(&order_a.order_no).await.unwrap().status,
        OrderStatus::Refunding
    );
    mock.set_refund_status(RefundStatus::Success);

    // Tenant isolation for orders and usage.
    assert!(
        recharge
            .list_orders(tenant_b.id, 10, 0)
            .await
            .unwrap()
            .is_empty()
    );
    let tenant_orders = recharge.list_orders(tenant.id, 2, 0).await.unwrap();
    assert_eq!(tenant_orders.len(), 2);
    assert!(tenant_orders.iter().all(|o| o.tenant_id == tenant.id));
    assert!(
        store
            .list_usage(&UsageFilter {
                tenant_id: Some(tenant_b.id),
                ..Default::default()
            })
            .await
            .unwrap()
            .is_empty()
    );

    db.cleanup().await;
}

async fn recharges_mark_paid(
    recharge: &RechargeService,
    order_no: &str,
    amount: i64,
) -> mofa_kernel::enterprise::RechargeOrder {
    let body = json!({
        "event_id": format!("evt-pay-{order_no}"),
        "order_no": order_no,
        "txn_id": format!("txn-{order_no}"),
        "amount": amount,
        "currency": "CNY",
        "paid": true,
    })
    .to_string()
    .into_bytes();
    match recharge
        .handle_webhook(PaymentChannelKind::Alipay, &HashMap::new(), &body)
        .await
        .unwrap()
    {
        WebhookOutcome::Processed { order, .. } => order,
        other => panic!("unexpected outcome: {other:?}"),
    }
}
