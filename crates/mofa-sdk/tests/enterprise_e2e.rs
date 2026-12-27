//! SDK-only end-to-end tests for enterprise billing, governed tools, metered
//! LLM calls and durable workflows.
//!
//! These tests import exclusively from `mofa_sdk` (plus test helpers
//! `sqlx`, `chrono`, `serde_json`, `tokio`, `uuid` and `async_trait`) and
//! require `MOFA_TEST_DATABASE_URL` pointing at a PostgreSQL database where
//! temporary schemas can be created. Every test runs in an isolated schema
//! (`mofa_ent_test_*` / `mofa_wf_test_*`) and drops it afterwards; when the
//! variable is unset or blank all tests are skipped.

#![cfg(feature = "enterprise")]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use mofa_sdk::data::{
    DataSourceKind, DataSourceRecord, MapSecretResolver, PostgresDataSourceService,
    PostgresDataSourceStore,
};
use mofa_sdk::enterprise::{
    BillingService, BudgetCheck, BudgetPeriod, BudgetRule, BudgetScopeType, CallMeter,
    CreditOwnerType, Currency, EnterpriseBillingConfig, EnterpriseError, EnterpriseServices,
    IdentityService, LedgerType, Plan, PlanPeriod, PostgresEnterpriseStore, PricingService,
    QuotaService, UsageFilter, UsageGroupBy, UsageRecord, UsageStatus, UserRole, UserStatus,
};
use mofa_sdk::kernel::{
    AgentResult, CompensationHandler, ToolApprovalDecision, ToolApprovalProvider,
    ToolApprovalRequest, ToolApprovalStatus, ToolContext,
};
use mofa_sdk::llm::{LLMAgentBuilder, LLMClient, LLMConfig, LLMError, MockLLMProvider};
use mofa_sdk::plugins::{
    InMemoryIdempotencyStore, InMemoryOutboxStore, PluginError, PluginResult, ToolCall,
    ToolDefinition, ToolExecutor, ToolGovernanceConfig, ToolGovernor, ToolPlugin, ToolResult,
};
use mofa_sdk::workflow::{
    NodeRunStatus, PostgresWorkflowRuntimeStore, ReplayRunOptions, ResumeRunOptions,
    StartRunOptions, TaskCallContext, TaskHandler, TaskHandlerFuture, WorkflowDefinition,
    WorkflowDefinitionRecord, WorkflowExecutionEngine, WorkflowNodeRun, WorkflowRun,
    WorkflowRunStatus, WorkflowRuntime, WorkflowRuntimeError, WorkflowRuntimeStore,
};
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

// ─────────────────────────────────────────────────────────────────────────────
// Test harness
// ─────────────────────────────────────────────────────────────────────────────

fn test_db_url() -> Option<String> {
    let url = std::env::var("MOFA_TEST_DATABASE_URL").ok()?;
    if url.trim().is_empty() {
        None
    } else {
        Some(url)
    }
}

fn parse_pg_url(url: &str) -> Option<(String, String, String, u16, String)> {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))?;
    let (auth, hostpart) = rest.split_once('@')?;
    let (user, pass) = auth.split_once(':')?;
    let (hostport, database) = hostpart.split_once('/')?;
    let db = database.split('?').next().unwrap_or(database);
    let (host, port) = match hostport.split_once(':') {
        Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()?),
        None => (hostport.to_string(), 5432),
    };
    Some((
        user.to_string(),
        pass.to_string(),
        host,
        port,
        db.to_string(),
    ))
}

struct EnterpriseDb {
    url: String,
    schema: String,
    store: PostgresEnterpriseStore,
}

impl EnterpriseDb {
    async fn setup() -> Option<Self> {
        let url = test_db_url()?;
        let schema = format!("mofa_ent_test_{}", Uuid::now_v7().simple());
        let store = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
            .await
            .expect("connect enterprise postgres");
        store.run_migrations().await.expect("enterprise migrations");
        Some(Self { url, schema, store })
    }

    fn arc(&self) -> Arc<dyn mofa_sdk::enterprise::EnterpriseStore> {
        Arc::new(self.store.clone())
    }

    async fn cleanup(self) {
        self.store.pool().close().await;
        drop_schema(&self.url, &self.schema).await;
    }
}

struct WorkflowDb {
    url: String,
    schema: String,
    store: Arc<PostgresWorkflowRuntimeStore>,
    runtime: WorkflowRuntime,
}

impl WorkflowDb {
    async fn setup() -> Option<Self> {
        let url = test_db_url()?;
        let schema = format!("mofa_wf_test_{}", Uuid::now_v7().simple());
        let store = PostgresWorkflowRuntimeStore::connect_with_schema(&url, &schema)
            .await
            .expect("connect workflow postgres");
        store.run_migrations().await.expect("workflow migrations");
        let store = Arc::new(store);
        let runtime = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
        Some(Self {
            url,
            schema,
            store,
            runtime,
        })
    }

    async fn cleanup(self) {
        self.store.pool().close().await;
        drop_schema(&self.url, &self.schema).await;
    }
}

async fn drop_schema(url: &str, schema: &str) {
    if let Ok(admin) = PgPoolOptions::new().max_connections(1).connect(url).await {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(&admin)
            .await;
        admin.close().await;
    }
}

fn definition(value: Value) -> WorkflowDefinition {
    serde_json::from_value(value).expect("valid workflow definition")
}

fn handler<F>(f: F) -> TaskHandler
where
    F: Fn(TaskCallContext) -> TaskHandlerFuture + Send + Sync + 'static,
{
    Arc::new(f)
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
        agent_id: Some("sdk-agent".to_string()),
        session_id: Some("sdk-session".to_string()),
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
        token_source: mofa_sdk::enterprise::TokenSource::Provider,
        billing_status: mofa_sdk::enterprise::BillingStatus::Pending,
        status: UsageStatus::Success,
        error_message: None,
        hold_id: None,
        occurred_at: Utc::now(),
    }
}

async fn setup_pricing(store: &Arc<dyn mofa_sdk::enterprise::EnterpriseStore>) {
    let pricing = PricingService::new(store.clone());
    pricing
        .create_credit_rate(Currency::Cny, 1_000_000)
        .await
        .expect("credit rate");
    let mut rule = mofa_sdk::enterprise::PriceRule::new(
        None,
        "openai",
        "mock-model",
        Currency::Cny,
        1_000_000,
        2_000_000,
        0,
    )
    .expect("price rule");
    rule.effective_from = Utc::now() - ChronoDuration::hours(1);
    pricing.create_price_rule(rule).await.expect("create rule");
}

// ─────────────────────────────────────────────────────────────────────────────
// 1. Enterprise identity, pricing, credits, budgets, quotas and usage loop
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn enterprise_billing_loop() {
    let Some(db) = EnterpriseDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let services =
        EnterpriseServices::new(store.clone()).with_bootstrap_admin_key("sdk-bootstrap-secret");
    let identity = &services.identity;
    let pricing = &services.pricing;
    let credits = &services.credits;
    let budgets = &services.budgets;
    let billing = &services.billing;

    // Bootstrap admin authentication and tenant/user/API-key lifecycle.
    let admin = identity.authenticate("sdk-bootstrap-secret").await.unwrap();
    assert!(admin.is_platform_admin);
    assert!(admin.has_scope("anything"));
    assert!(identity.authenticate("wrong-secret").await.is_err());

    let tenant = identity
        .create_tenant("SDK Corp", "sdk-corp", Currency::Cny)
        .await
        .unwrap();
    assert_eq!(tenant.status, mofa_sdk::enterprise::TenantStatus::Active);
    assert!(
        identity
            .create_tenant("Duplicate", "sdk-corp", Currency::Cny)
            .await
            .is_err()
    );
    let user = identity
        .create_user(tenant.id, "alice@sdk.test", "Alice", UserRole::TenantAdmin)
        .await
        .unwrap();
    assert_eq!(user.email, "alice@sdk.test");

    let issued = identity
        .create_api_key(
            tenant.id,
            Some(user.id),
            "sdk-laptop",
            vec!["chat:write".into(), "usage:read".into()],
            None,
        )
        .await
        .unwrap();
    assert!(issued.plaintext_key.starts_with("mofa_"));
    assert!(!issued.key.key_hash.contains(&issued.plaintext_key));
    assert_eq!(issued.key.key_hash.len(), 64);
    let ctx = identity.authenticate(&issued.plaintext_key).await.unwrap();
    assert_eq!(ctx.tenant_id, tenant.id);
    assert_eq!(ctx.user_id, Some(user.id));
    ctx.require_scope("chat:write").unwrap();
    assert!(ctx.require_scope("admin:all").is_err());

    // Append-only, tenant-scoped audit logs.
    identity
        .audit(
            Some(tenant.id),
            "tenant_admin",
            Some(user.id),
            "api_key.create",
            "api_key",
            &issued.key.id.to_string(),
            Some("req-audit-1".into()),
            Some("127.0.0.1".into()),
            Some(json!({ "name": "sdk-laptop" })),
        )
        .await
        .unwrap();
    let logs = store.list_audit_logs(Some(tenant.id), 10, 0).await.unwrap();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].action, "api_key.create");
    assert!(
        store
            .list_audit_logs(Some(Uuid::now_v7()), 10, 0)
            .await
            .unwrap()
            .is_empty()
    );

    // Revocation, disabled user and suspended tenant all block authentication.
    let revoked = identity
        .revoke_api_key(tenant.id, issued.key.id)
        .await
        .unwrap();
    assert_eq!(revoked.status, mofa_sdk::enterprise::ApiKeyStatus::Revoked);
    assert!(identity.authenticate(&issued.plaintext_key).await.is_err());
    let active_key = identity
        .create_api_key(
            tenant.id,
            Some(user.id),
            "sdk-active",
            vec!["chat:write".into()],
            None,
        )
        .await
        .unwrap();
    let mut disabled = user.clone();
    disabled.status = UserStatus::Disabled;
    identity.update_user(&disabled).await.unwrap();
    assert!(
        identity
            .authenticate(&active_key.plaintext_key)
            .await
            .is_err()
    );
    identity.update_user(&user).await.unwrap();
    assert!(
        identity
            .authenticate(&active_key.plaintext_key)
            .await
            .is_ok()
    );
    let mut suspended = tenant.clone();
    suspended.status = mofa_sdk::enterprise::TenantStatus::Suspended;
    identity.update_tenant(&suspended).await.unwrap();
    assert!(
        identity
            .authenticate(&active_key.plaintext_key)
            .await
            .is_err()
    );
    identity.update_tenant(&tenant).await.unwrap();

    // Pricing: credit rates, rule precedence, currency/disabled/expired filters.
    pricing
        .create_credit_rate(Currency::Cny, 1_000_000)
        .await
        .unwrap();
    pricing
        .create_credit_rate(Currency::Usd, 1_200_000)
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
    let make_rule = |tenant_id: Option<Uuid>,
                     provider: &str,
                     pattern: &str,
                     currency: Currency,
                     input: i64,
                     output: i64| {
        let mut rule = mofa_sdk::enterprise::PriceRule::new(
            tenant_id, provider, pattern, currency, input, output, 0,
        )
        .unwrap();
        rule.effective_from = now - ChronoDuration::hours(2);
        rule
    };
    pricing
        .create_price_rule(make_rule(
            None,
            "OpenAI",
            "gpt-4*",
            Currency::Cny,
            1_000_000,
            1_000_000,
        ))
        .await
        .unwrap();
    pricing
        .create_price_rule(make_rule(
            None,
            "openai",
            "gpt-4o",
            Currency::Cny,
            3_000_000,
            4_000_000,
        ))
        .await
        .unwrap();
    pricing
        .create_price_rule(make_rule(
            None,
            "openai",
            "gpt-4o",
            Currency::Usd,
            9_000_000,
            9_000_000,
        ))
        .await
        .unwrap();
    let mut disabled_rule = make_rule(None, "openai", "secret", Currency::Cny, 1, 1);
    disabled_rule.enabled = false;
    pricing.create_price_rule(disabled_rule).await.unwrap();
    let mut expired_rule = make_rule(None, "openai", "legacy", Currency::Cny, 1, 1);
    expired_rule.effective_from = now - ChronoDuration::days(2);
    expired_rule.effective_to = Some(now - ChronoDuration::days(1));
    pricing.create_price_rule(expired_rule).await.unwrap();
    let resolved = pricing
        .resolve_price(tenant.id, "openai", "gpt-4o", now)
        .await
        .unwrap();
    assert_eq!(resolved.input_price_micros_per_1k, 3_000_000);
    assert_eq!(resolved.microcredits_per_fiat_unit, 1_000_000);
    assert_eq!(
        pricing
            .resolve_price(tenant.id, "openai", "gpt-4-turbo", now)
            .await
            .unwrap()
            .input_price_micros_per_1k,
        1_000_000
    );
    for model in ["secret", "legacy", "unknown"] {
        assert!(matches!(
            pricing.resolve_price(tenant.id, "openai", model, now).await,
            Err(EnterpriseError::PriceNotFound { .. })
        ));
    }
    let override_rule = make_rule(
        Some(tenant.id),
        "openai",
        "gpt-4*",
        Currency::Cny,
        5_000_000,
        6_000_000,
    );
    pricing
        .create_price_rule(override_rule.clone())
        .await
        .unwrap();
    assert_eq!(
        pricing
            .resolve_price(tenant.id, "openai", "gpt-4o", now)
            .await
            .unwrap()
            .price_id,
        override_rule.id
    );
    assert!(pricing.delete_price_rule(override_rule.id).await.unwrap());
    assert_eq!(
        pricing
            .resolve_price(tenant.id, "openai", "gpt-4o", now)
            .await
            .unwrap()
            .input_price_micros_per_1k,
        3_000_000
    );
    let usd_tenant = identity
        .create_tenant("USD Corp", "usd-corp", Currency::Usd)
        .await
        .unwrap();
    assert_eq!(
        pricing
            .resolve_price(usd_tenant.id, "openai", "gpt-4o", now)
            .await
            .unwrap()
            .currency,
        Currency::Usd
    );

    // Credits: idempotent grant, hold, settle, release, fail_call, expire, adjust.
    let grant = credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            2_000_000,
            "sdk-grant-1",
            Some("admin".into()),
            Some("welcome".into()),
        )
        .await
        .unwrap();
    assert_eq!(grant.tx_type, LedgerType::Grant);
    let replay = credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            2_000_000,
            "sdk-grant-1",
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(replay.id, grant.id);
    assert!(matches!(
        credits
            .grant(
                tenant.id,
                CreditOwnerType::Tenant,
                tenant.id,
                10,
                "sdk-grant-1",
                None,
                None,
            )
            .await,
        Err(EnterpriseError::IdempotencyConflict(_))
    ));

    let expires = Utc::now() + ChronoDuration::minutes(5);
    let hold = credits
        .place_hold(tenant.id, Some(user.id), "sdk-req-1", 500_000, expires)
        .await
        .unwrap();
    assert_eq!(hold.owner_type, CreditOwnerType::Tenant);
    assert_eq!(
        credits
            .place_hold(tenant.id, Some(user.id), "sdk-req-1", 500_000, expires)
            .await
            .unwrap()
            .id,
        hold.id
    );
    let settled = credits
        .settle(
            hold.id,
            250_000,
            sample_usage(tenant.id, Some(user.id), "sdk-usage-1", 250_000),
        )
        .await
        .unwrap();
    assert_eq!(settled.tx_type, LedgerType::Consume);
    assert_eq!(settled.amount_microcredits, -250_000);
    assert_eq!(
        credits
            .settle(
                hold.id,
                250_000,
                sample_usage(tenant.id, Some(user.id), "sdk-usage-1", 250_000),
            )
            .await
            .unwrap()
            .id,
        settled.id
    );
    let account = credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account.balance_microcredits, 1_750_000);
    assert_eq!(account.reserved_microcredits, 0);

    let hold_r = credits
        .place_hold(
            tenant.id,
            Some(user.id),
            "sdk-req-release",
            100_000,
            expires,
        )
        .await
        .unwrap();
    assert_eq!(
        credits
            .release(hold_r.id, "cancelled")
            .await
            .unwrap()
            .unwrap()
            .status,
        mofa_sdk::enterprise::HoldStatus::Released
    );
    let hold_f = credits
        .place_hold(tenant.id, Some(user.id), "sdk-req-fail", 50_000, expires)
        .await
        .unwrap();
    let mut failed_usage = sample_usage(tenant.id, Some(user.id), "sdk-usage-fail", 0);
    failed_usage.status = UsageStatus::Failed;
    credits
        .fail_call(Some(hold_f.id), failed_usage, "upstream timeout")
        .await
        .unwrap();
    let hold_e = credits
        .place_hold(
            tenant.id,
            Some(user.id),
            "sdk-req-expire",
            10_000,
            Utc::now() - ChronoDuration::seconds(1),
        )
        .await
        .unwrap();
    assert!(credits.expire_holds(Utc::now()).await.unwrap() >= 1);
    assert_eq!(
        store.get_hold(hold_e.id).await.unwrap().unwrap().status,
        mofa_sdk::enterprise::HoldStatus::Expired
    );
    credits
        .adjust(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            -50_000,
            "sdk-adjust-1",
            Some("admin".into()),
            Some("correction".into()),
        )
        .await
        .unwrap();
    assert!(matches!(
        credits
            .place_hold(tenant.id, Some(user.id), "sdk-req-nsf", 10_000_000, expires)
            .await,
        Err(EnterpriseError::InsufficientCredits { .. })
    ));

    // Usage aggregation and quota summary/enforcement.
    let filter = UsageFilter {
        tenant_id: Some(tenant.id),
        status: Some(UsageStatus::Success),
        ..Default::default()
    };
    let summary = store.summarize_usage(&filter).await.unwrap();
    assert_eq!(summary.total_calls, 1);
    assert_eq!(summary.total_microcredits, 250_000);
    assert_eq!(summary.total_tokens, 1200);
    let groups = store
        .usage_by_group(&filter, UsageGroupBy::Model)
        .await
        .unwrap();
    assert!(groups.iter().any(|g| g.key == "gpt-4o"));
    let (microcredits, tokens) = store
        .usage_totals_since(
            Some(tenant.id),
            None,
            None,
            None,
            Utc::now() - ChronoDuration::hours(1),
        )
        .await
        .unwrap();
    // Both the settled record and the failed-call record count toward tokens.
    assert_eq!(microcredits, 250_000);
    assert_eq!(tokens, 2400);

    let mut daily = BudgetRule::new(
        tenant.id,
        BudgetScopeType::Tenant,
        tenant.id.to_string(),
        BudgetPeriod::Daily,
        Some(400_000),
        Some(5_000),
    )
    .unwrap();
    budgets.upsert_budget(&daily).await.unwrap();
    let check = BudgetCheck {
        tenant_id: tenant.id,
        user_id: Some(user.id),
        agent_id: Some("sdk-agent".into()),
        session_id: Some("sdk-session".into()),
        requested_microcredits: 100_000,
        requested_tokens: 500,
        now: Utc::now(),
    };
    budgets.check_budget(&check).await.unwrap();
    assert!(matches!(
        budgets
            .check_budget(&BudgetCheck {
                requested_microcredits: 200_000,
                ..check.clone()
            })
            .await,
        Err(EnterpriseError::BudgetExceeded(_))
    ));
    assert!(matches!(
        budgets
            .check_budget(&BudgetCheck {
                requested_microcredits: 0,
                requested_tokens: 3_000,
                ..check.clone()
            })
            .await,
        Err(EnterpriseError::BudgetExceeded(_))
    ));
    let quotas = QuotaService::new(store.clone());
    let quota_summary = quotas.summary(tenant.id, Utc::now()).await.unwrap();
    assert_eq!(quota_summary.usage.total_microcredits, 250_000);
    assert_eq!(quota_summary.quotas.len(), 1);
    assert_eq!(quota_summary.quotas[0].used_microcredits, 250_000);
    assert_eq!(
        quota_summary.quotas[0].remaining_microcredits,
        Some(150_000)
    );
    assert!(
        quotas
            .exceeded(tenant.id, Utc::now())
            .await
            .unwrap()
            .is_empty()
    );
    daily.max_microcredits = Some(100_000);
    daily.updated_at = Utc::now();
    budgets.upsert_budget(&daily).await.unwrap();
    assert_eq!(
        quotas.exceeded(tenant.id, Utc::now()).await.unwrap().len(),
        1
    );
    daily.max_microcredits = Some(1_000_000);
    daily.updated_at = Utc::now();
    budgets.upsert_budget(&daily).await.unwrap();
    assert!(budgets.delete_budget(daily.id).await.unwrap());
    assert!(!budgets.delete_budget(daily.id).await.unwrap());

    // Plans, subscriptions, plan quota limits and statements.
    let mut plan = Plan::new(
        "sdk-pro",
        "SDK Pro",
        2_900,
        Currency::Cny,
        PlanPeriod::Monthly,
        100_000,
        false,
    )
    .unwrap();
    plan.quota_limits = Some(json!({ "workflows": 10 }));
    billing.create_plan(plan).await.unwrap();
    let subscription = billing
        .subscribe(tenant.id, None, "sdk-pro", true)
        .await
        .unwrap();
    assert_eq!(
        subscription.status,
        mofa_sdk::enterprise::SubscriptionStatus::Active
    );
    let quota_summary = quotas.summary(tenant.id, Utc::now()).await.unwrap();
    let plan_quota = quota_summary.plan.expect("active plan quota");
    assert_eq!(plan_quota.plan_code, "sdk-pro");
    assert_eq!(plan_quota.quota_limits, Some(json!({ "workflows": 10 })));
    let now = Utc::now();
    let statement = billing
        .generate_statement(
            tenant.id,
            None,
            now - ChronoDuration::hours(1),
            now + ChronoDuration::minutes(5),
        )
        .await
        .unwrap();
    assert_eq!(
        statement.status,
        mofa_sdk::enterprise::StatementStatus::Draft
    );
    assert_eq!(statement.currency, Currency::Cny);

    db.cleanup().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 2. Governed tools + metered LLM calls through SDK-only APIs
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct SdkBusinessTool {
    definition: ToolDefinition,
    contexts: Arc<Mutex<Vec<ToolContext>>>,
}

impl SdkBusinessTool {
    fn new(contexts: Arc<Mutex<Vec<ToolContext>>>) -> Self {
        Self {
            definition: ToolDefinition {
                name: "sdk.business.write".to_string(),
                description: "Write a business record".to_string(),
                parameters: json!({ "type": "object" }),
                requires_confirmation: true,
            },
            contexts,
        }
    }
}

#[async_trait]
impl ToolExecutor for SdkBusinessTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn execute(&self, arguments: Value) -> PluginResult<Value> {
        if arguments.get("fail").and_then(Value::as_bool) == Some(true) {
            return Err(PluginError::ExecutionFailed("business failure".into()));
        }
        Ok(json!({
            "written": true,
            "amount": arguments.get("amount").cloned().unwrap_or(Value::Null)
        }))
    }

    fn required_permissions(&self) -> Vec<String> {
        vec!["business:write".into()]
    }

    fn requires_confirmation(&self) -> bool {
        true
    }

    async fn execute_with_context(
        &self,
        arguments: Value,
        ctx: &ToolContext,
    ) -> PluginResult<Value> {
        self.contexts.lock().unwrap().push(ctx.clone());
        self.execute(arguments).await
    }
}

#[derive(Clone)]
struct SdkSlowTool {
    definition: ToolDefinition,
}

#[async_trait]
impl ToolExecutor for SdkSlowTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn execute(&self, _arguments: Value) -> PluginResult<Value> {
        tokio::time::sleep(Duration::from_millis(400)).await;
        Ok(json!({ "slow": true }))
    }
}

struct SdkApprovalProvider {
    decisions: Mutex<VecDeque<ToolApprovalDecision>>,
}

#[async_trait]
impl ToolApprovalProvider for SdkApprovalProvider {
    async fn request_approval(
        &self,
        _request: &ToolApprovalRequest,
    ) -> AgentResult<ToolApprovalDecision> {
        Ok(self
            .decisions
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| ToolApprovalDecision::approved(None)))
    }
}

struct SdkCompensation {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompensationHandler for SdkCompensation {
    async fn compensate(
        &self,
        _ctx: &ToolContext,
        _input: &Value,
        _output: &Value,
    ) -> AgentResult<()> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

#[tokio::test]
async fn governed_tools_and_metered_llm() {
    let Some(db) = EnterpriseDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.arc();
    let services = Arc::new(EnterpriseServices::new(store.clone()));
    let tenant = services
        .identity
        .create_tenant("SDK Tools", "sdk-tools", Currency::Cny)
        .await
        .unwrap();
    let user = services
        .identity
        .create_user(tenant.id, "bob@sdk.test", "Bob", UserRole::Member)
        .await
        .unwrap();
    setup_pricing(&store).await;
    services
        .credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            5_000_000,
            "sdk-tools-grant",
            None,
            None,
        )
        .await
        .unwrap();
    let mut budget = BudgetRule::new(
        tenant.id,
        BudgetScopeType::Tenant,
        tenant.id.to_string(),
        BudgetPeriod::Daily,
        Some(10_000_000),
        None,
    )
    .unwrap();
    services.budgets.upsert_budget(&budget).await.unwrap();

    // Build a governed tool plugin using SDK-only types.
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let compensation = Arc::new(SdkCompensation {
        calls: Arc::new(AtomicUsize::new(0)),
    });
    let decisions = Arc::new(SdkApprovalProvider {
        decisions: Mutex::new(VecDeque::from(vec![
            ToolApprovalDecision::rejected("manager denied"),
            ToolApprovalDecision::approved(Some("ok".into())),
            ToolApprovalDecision::approved(None),
            ToolApprovalDecision::approved(None),
            ToolApprovalDecision::approved(None),
            ToolApprovalDecision::approved(None),
        ])),
    });
    let idem = Arc::new(InMemoryIdempotencyStore::new());
    let outbox = Arc::new(InMemoryOutboxStore::new());
    let governor = Arc::new(
        ToolGovernor::new(idem.clone(), outbox.clone())
            .with_approval_provider(decisions)
            .with_config(ToolGovernanceConfig {
                default_timeout: Some(Duration::from_millis(80)),
                ..Default::default()
            })
            .with_compensation("sdk.business.write", compensation.clone()),
    );
    let mut plugin = ToolPlugin::new("sdk-governed-tools").with_governor(governor.clone());
    plugin.register_tool(SdkBusinessTool::new(contexts.clone()));
    plugin.register_tool(SdkSlowTool {
        definition: ToolDefinition {
            name: "sdk.slow".to_string(),
            description: "Intentionally slow tool".to_string(),
            parameters: json!({ "type": "object" }),
            requires_confirmation: false,
        },
    });

    let base_ctx = || {
        ToolContext::new()
            .with_tenant(tenant.id.to_string())
            .with_user(user.id.to_string())
            .with_agent("sdk-tool-agent")
            .with_run(Uuid::now_v7().to_string())
            .with_metadata("outbox_topic", json!("sdk.business.events"))
    };
    let call = |name: &str, args: Value| ToolCall {
        name: name.to_string(),
        arguments: args,
        call_id: format!("call-{name}"),
    };

    // Permission denial (wildcard permissions are supported).
    let denied = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "amount": 10 })),
            &base_ctx().with_permissions(["read:only"]),
        )
        .await
        .unwrap();
    assert!(!denied.success);
    assert!(
        denied
            .error
            .as_deref()
            .unwrap()
            .contains("permission denied")
    );
    assert!(contexts.lock().unwrap().is_empty());

    // Approval rejection.
    let rejected = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "amount": 10 })),
            &base_ctx().with_permissions(["business:*"]),
        )
        .await
        .unwrap();
    assert!(!rejected.success);
    assert!(
        rejected
            .error
            .as_deref()
            .unwrap()
            .contains("approval rejected: manager denied")
    );

    // Approval granted: tool executes, records context and emits an outbox entry.
    let approved = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "amount": 42 })),
            &base_ctx().with_permissions(["business:write"]),
        )
        .await
        .unwrap();
    assert!(approved.success, "{:?}", approved.error);
    assert_eq!(approved.result, json!({ "written": true, "amount": 42 }));
    assert_eq!(contexts.lock().unwrap().len(), 1);
    assert_eq!(outbox.pending_count(), 1);
    let entry = &outbox.snapshot()[0];
    assert_eq!(entry.topic, "sdk.business.events");
    assert_eq!(
        entry.tenant_id.as_deref(),
        Some(tenant.id.to_string().as_str())
    );
    assert_eq!(
        entry.metadata.get("tool"),
        Some(&json!("sdk.business.write"))
    );

    // Idempotent replay returns the stored result without re-executing.
    let idem_ctx = base_ctx()
        .with_permissions(["*"])
        .with_idempotency_key("sdk-idem-1");
    let first = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "amount": 7 })),
            &idem_ctx,
        )
        .await
        .unwrap();
    assert!(first.success, "{:?}", first.error);
    let replay = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "amount": 7 })),
            &idem_ctx,
        )
        .await
        .unwrap();
    assert_eq!(replay.result, first.result);
    assert_eq!(contexts.lock().unwrap().len(), 2);
    assert!(idem.snapshot().iter().any(|record| {
        record.key == format!("{}:sdk.business.write:sdk-idem-1", tenant.id)
            && record.result == Some(first.result.clone())
    }));

    // Timeout and expired deadline checks.
    let timed_out = plugin
        .call_tool_with_context(call("sdk.slow", json!({})), &base_ctx())
        .await
        .unwrap();
    assert!(!timed_out.success);
    assert!(timed_out.error.unwrap().contains("timed out"));
    let expired_ctx = base_ctx().with_deadline(Utc::now() - ChronoDuration::seconds(1));
    let expired = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({})),
            &expired_ctx.with_permissions(["*"]),
        )
        .await
        .unwrap();
    assert!(!expired.success);
    assert!(expired.error.unwrap().contains("timed out"));

    // Compensation runs when the governed operation fails.
    let failed = plugin
        .call_tool_with_context(
            call("sdk.business.write", json!({ "fail": true })),
            &base_ctx().with_permissions(["*"]),
        )
        .await
        .unwrap();
    assert!(!failed.success);
    assert!(failed.error.unwrap().contains("business failure"));
    assert_eq!(compensation.calls.load(Ordering::SeqCst), 1);

    // Missing tools and invalid arguments return Err; governance failures
    // return Ok(ToolResult { success: false, error: Some(..) }).
    assert!(
        plugin
            .call_tool_with_context(call("does.not.exist", json!({})), &base_ctx())
            .await
            .is_err()
    );
    let mut plain = ToolPlugin::new("sdk-plain-tools");
    plain.register_tool(SdkBusinessTool::new(contexts.clone()));
    let plain_ctx = base_ctx().with_permissions(["*"]);
    assert!(
        plain
            .call_tool_with_context(
                call("sdk.business.write", json!({})),
                &plain_ctx
                    .clone()
                    .with_approval_status(ToolApprovalStatus::Rejected),
            )
            .await
            .is_err()
    );
    assert!(
        plain
            .call_tool_with_context(
                call("sdk.business.write", json!({})),
                &plain_ctx
                    .clone()
                    .with_approval_status(ToolApprovalStatus::Pending),
            )
            .await
            .is_err()
    );
    let plain_ok = plain
        .call_tool_with_context(call("sdk.business.write", json!({})), &plain_ctx)
        .await
        .unwrap();
    assert!(plain_ok.success);

    // Metered LLM calls: hold, settle and usage records.
    let provider = Arc::new(MockLLMProvider::new("mock").with_default_response("metered reply"));
    let client = LLMClient::new(provider.clone()).with_billing_services(
        services.clone(),
        tenant.id,
        Some(user.id),
    );
    let response = client
        .chat()
        .user("hello billing")
        .max_tokens(64)
        .send()
        .await
        .unwrap();
    assert_eq!(response.content(), Some("metered reply"));
    let usage = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].model, "mock-model");
    assert_eq!(usage[0].provider, "openai");
    assert_eq!(
        usage[0].billing_status,
        mofa_sdk::enterprise::BillingStatus::Settled
    );
    assert!(usage[0].total_microcredits > 0);
    assert_eq!(
        usage[0].token_source,
        mofa_sdk::enterprise::TokenSource::Estimated
    );
    let account = services
        .credits
        .get_account(CreditOwnerType::Tenant, tenant.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        account.balance_microcredits,
        5_000_000 - usage[0].total_microcredits
    );

    // ToolContext billing scope propagation via ChatRequestBuilder.
    let tool_ctx = ToolContext::new()
        .with_tenant(tenant.id.to_string())
        .with_user(user.id.to_string())
        .with_agent("sdk-llm-agent")
        .with_session("sdk-session-1");
    let metered_with_ctx = client
        .chat()
        .user("with context")
        .max_tokens(64)
        .with_billing_context(services.clone(), &tool_ctx)
        .with_tool_context(tool_ctx.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(metered_with_ctx.content(), Some("metered reply"));
    let context_usage = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            agent_id: Some("sdk-llm-agent".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(context_usage.len(), 1);
    assert_eq!(context_usage[0].agent_id.as_deref(), Some("sdk-llm-agent"));
    assert_eq!(
        context_usage[0].session_id.as_deref(),
        Some("sdk-session-1")
    );
    assert_eq!(context_usage[0].user_id, Some(user.id));

    // LLMAgentBuilder metered path.
    let agent = LLMAgentBuilder::new()
        .with_id("sdk-metered-agent")
        .with_provider(provider.clone())
        .with_max_tokens(64)
        .with_billing_services(services.clone(), tenant.id, Some(user.id))
        .build();
    assert_eq!(agent.ask("hello agent").await.unwrap(), "metered reply");
    let usage = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(usage.len(), 3);

    // Unpriced model -> ModelNotFound.
    let unpriced = LLMClient::with_config(
        provider.clone(),
        LLMConfig {
            default_model: Some("unpriced-model".into()),
            ..Default::default()
        },
    )
    .with_billing_services(services.clone(), tenant.id, Some(user.id));
    assert!(matches!(
        unpriced.chat().user("nope").send().await,
        Err(LLMError::ModelNotFound(_))
    ));

    // Budget denial -> QuotaExceeded, without charging additional credits.
    budget.max_microcredits = Some(1);
    budget.updated_at = Utc::now();
    services.budgets.upsert_budget(&budget).await.unwrap();
    assert!(matches!(
        client.chat().user("blocked").send().await,
        Err(LLMError::QuotaExceeded(_))
    ));
    let settled_calls = store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant.id),
            status: Some(UsageStatus::Success),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(settled_calls.len(), 3);

    // Restore the budget before exercising the direct CallMeter API.
    budget.max_microcredits = Some(10_000_000);
    budget.updated_at = Utc::now();
    services.budgets.upsert_budget(&budget).await.unwrap();

    // CallMeter can also be started directly through the SDK enterprise facade.
    let meter = CallMeter::start(
        services.clone(),
        tenant.id,
        Some(user.id),
        "mock-model",
        10,
        20,
    )
    .await
    .unwrap();
    assert!(!meter.request_id().is_empty());
    meter.settle(20).await.unwrap();

    db.cleanup().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 3. Durable workflow lifecycle (versions, Wait/Resume, replay, recovery,
//    parallel/Join, loops, sub-workflows, compensation and cancel)
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn workflow_lifecycle() {
    let Some(db) = WorkflowDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let store = db.store.clone();
    let runtime = &db.runtime;
    let engine = runtime.engine();
    let tenant = Uuid::now_v7();

    let attempts = Arc::new(AtomicU32::new(0));
    let attempts_clone = attempts.clone();
    engine
        .register_function(
            "prepare",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "amount": amount * 2, "key": ctx.idempotency_key }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "flaky",
            handler(move |_ctx| {
                let attempts = attempts_clone.clone();
                Box::pin(async move {
                    let n = attempts.fetch_add(1, Ordering::SeqCst) + 1;
                    Err(format!("boom #{n}"))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "compensate",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "compensated": true,
                        "failed_node": ctx.input.get("node_id").cloned().unwrap_or(Value::Null),
                        "error_seen": ctx.input.get("error").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "branch_a",
            handler(|_ctx| Box::pin(async move { Ok(json!({ "a": 1 })) })),
        )
        .await;
    engine
        .register_function(
            "branch_b",
            handler(|_ctx| Box::pin(async move { Ok(json!({ "b": 2 })) })),
        )
        .await;
    engine
        .register_function(
            "finalize",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "accepted": true,
                        "review": ctx.input.get("review").cloned().unwrap_or(Value::Null),
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "increment",
            handler(|ctx| {
                Box::pin(async move {
                    let value = ctx.input.get("value").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "value": value + 1 }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "child",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "version": "child-v1",
                        "iterations": ctx.input.get("iterations").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;

    let review = definition(json!({
        "metadata": { "id": "sdk-review", "name": "SDK Review", "version": "1.0.0" },
        "config": {
            "enable_checkpoints": true,
            "input_schema": {
                "type": "object",
                "required": ["amount"],
                "properties": { "amount": { "type": "integer" } }
            }
        },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare", "executor_type": "function", "function": "prepare" },
            { "type": "wait", "id": "approve", "name": "Approval", "event_type": "manager.approval" },
            { "type": "task", "id": "finalize", "name": "Finalize", "executor_type": "function", "function": "finalize" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "approve" },
            { "from": "approve", "to": "finalize" },
            { "from": "finalize", "to": "end" }
        ]
    }));
    let saved = runtime.save_definition(tenant, &review).await.unwrap();
    assert_eq!(saved.version, "1.0.0");
    let fetched: WorkflowDefinitionRecord = runtime
        .get_definition(tenant, "sdk-review", None)
        .await
        .unwrap();
    assert_eq!(fetched.version, "1.0.0");

    let opts = StartRunOptions {
        tenant_id: tenant,
        workflow_id: "sdk-review".into(),
        version: None,
        input: json!({ "amount": 25 }),
        idempotency_key: Some("sdk-review-1".into()),
        created_by: None,
        wait: true,
    };
    assert!(matches!(
        runtime
            .start_run(StartRunOptions {
                input: json!({ "amount": "bad" }),
                ..opts.clone()
            })
            .await,
        Err(WorkflowRuntimeError::InvalidInput(_))
    ));
    let started = runtime.start_run(opts.clone()).await.unwrap();
    assert!(!started.replayed);
    assert_eq!(started.run.status, WorkflowRunStatus::Paused);
    assert_eq!(started.run.current_node_id.as_deref(), Some("approve"));
    let replay = runtime.start_run(opts.clone()).await.unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.run.id, started.run.id);
    let mut conflict = opts.clone();
    conflict.input = json!({ "amount": 30 });
    assert!(matches!(
        runtime.start_run(conflict).await,
        Err(WorkflowRuntimeError::Conflict(_))
    ));
    let checkpoint = runtime
        .get_checkpoint(tenant, started.run.id)
        .await
        .unwrap()
        .expect("checkpoint");
    assert_eq!(checkpoint.waiting_node_id.as_deref(), Some("approve"));

    // A fresh runtime sharing the store simulates a process restart.
    let restarted = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
    restarted
        .engine()
        .register_function(
            "prepare",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "amount": amount * 2, "key": ctx.idempotency_key }))
                })
            }),
        )
        .await;
    restarted
        .engine()
        .register_function(
            "finalize",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "accepted": true,
                        "review": ctx.input.get("review").cloned().unwrap_or(Value::Null),
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    let resumed = restarted
        .resume_run(ResumeRunOptions {
            tenant_id: tenant,
            run_id: started.run.id,
            node_id: Some("approve".into()),
            input: json!({ "decision": "approved" }),
        })
        .await
        .unwrap();
    assert_eq!(resumed.status, WorkflowRunStatus::Completed);
    assert_eq!(resumed.output.unwrap()["decision"], json!("approved"));
    let events = restarted
        .list_events(tenant, started.run.id, 0, 500)
        .await
        .unwrap();
    let event_types: Vec<&str> = events.iter().map(|e| e.event_type.as_str()).collect();
    for expected in [
        "run_created",
        "run_started",
        "node_started",
        "node_completed",
        "node_waiting",
        "run_paused",
        "run_resumed",
        "run_completed",
    ] {
        assert!(
            event_types.contains(&expected),
            "missing event {expected}: {event_types:?}"
        );
    }
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert!(matches!(
        restarted
            .resume_run(ResumeRunOptions {
                tenant_id: tenant,
                run_id: started.run.id,
                node_id: None,
                input: json!({}),
            })
            .await,
        Err(WorkflowRuntimeError::Conflict(_))
    ));

    // Replay a terminal run under a new idempotency key.
    let replayed = restarted
        .replay_run(ReplayRunOptions {
            tenant_id: tenant,
            run_id: started.run.id,
            version: None,
            idempotency_key: Some("sdk-review-replay".into()),
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    // Replay uses the source run's 1.0.0 definition and pauses at its Wait node.
    assert_eq!(replayed.run.status, WorkflowRunStatus::Paused);
    assert_ne!(replayed.run.id, started.run.id);
    let replay = restarted
        .replay_run(ReplayRunOptions {
            tenant_id: tenant,
            run_id: started.run.id,
            version: None,
            idempotency_key: Some("sdk-review-replay".into()),
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.run.id, replayed.run.id);
    let replay_events = restarted
        .list_events(tenant, started.run.id, 0, 500)
        .await
        .unwrap();
    assert!(replay_events.iter().any(|e| {
        e.event_type == "run_replayed" && e.payload["new_run_id"] == json!(replayed.run.id)
    }));

    // Version switching and activation.
    let v2 = definition(json!({
        "metadata": { "id": "sdk-review", "name": "SDK Review v2", "version": "2.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "end", "id": "end" }
        ],
        "edges": [ { "from": "start", "to": "end" } ]
    }));
    restarted.save_definition(tenant, &v2).await.unwrap();
    assert_eq!(
        restarted
            .get_definition(tenant, "sdk-review", None)
            .await
            .unwrap()
            .version,
        "2.0.0"
    );
    assert_eq!(
        restarted
            .get_definition(tenant, "sdk-review", Some("1.0.0"))
            .await
            .unwrap()
            .version,
        "1.0.0"
    );
    assert_eq!(
        restarted
            .list_versions(tenant, "sdk-review")
            .await
            .unwrap()
            .len(),
        2
    );
    assert!(
        restarted
            .activate_version(tenant, "sdk-review", "1.0.0")
            .await
            .unwrap()
            .active
    );

    // Retry + on_error compensation route.
    let compensating = definition(json!({
        "metadata": { "id": "sdk-compensating", "name": "Compensating" },
        "config": {
            "retry_policy": { "max_retries": 2, "retry_delay_ms": 1, "exponential_backoff": false, "max_delay_ms": 5 }
        },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "flaky", "name": "Flaky", "executor_type": "function", "function": "flaky",
              "config": { "on_error": "undo" } },
            { "type": "task", "id": "undo", "name": "Undo", "executor_type": "function", "function": "compensate" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "flaky" },
            { "from": "flaky", "to": "undo" },
            { "from": "undo", "to": "end" }
        ]
    }));
    runtime
        .save_definition(tenant, &compensating)
        .await
        .unwrap();
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-compensating".into(),
            version: None,
            input: json!({}),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(run.run.status, WorkflowRunStatus::Completed);
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
    assert_eq!(run.run.output.unwrap()["compensated"], json!(true));
    let node_runs = runtime.list_node_runs(tenant, run.run.id).await.unwrap();
    let flaky = node_runs.iter().find(|n| n.node_id == "flaky").unwrap();
    assert_eq!(flaky.status, NodeRunStatus::Failed);
    assert_eq!(flaky.attempt, 3);

    // Parallel branches + Join.
    let parallel = definition(json!({
        "metadata": { "id": "sdk-parallel", "name": "Parallel" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "parallel", "id": "fan", "name": "Fan" },
            { "type": "task", "id": "a", "name": "A", "executor_type": "function", "function": "branch_a" },
            { "type": "task", "id": "b", "name": "B", "executor_type": "function", "function": "branch_b" },
            { "type": "join", "id": "join", "name": "Join", "wait_for": ["a", "b"] },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "fan" },
            { "from": "fan", "to": "a" },
            { "from": "fan", "to": "b" },
            { "from": "a", "to": "join" },
            { "from": "b", "to": "join" },
            { "from": "join", "to": "end" }
        ]
    }));
    runtime.save_definition(tenant, &parallel).await.unwrap();
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-parallel".into(),
            version: None,
            input: json!({ "seed": 1 }),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(run.run.status, WorkflowRunStatus::Completed);
    assert_eq!(run.run.output.unwrap()["a"]["a"], json!(1));

    // Loop + sub-workflow.
    let child = definition(json!({
        "metadata": { "id": "sdk-child", "name": "Child", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "run", "name": "Run", "executor_type": "function", "function": "child" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "run" },
            { "from": "run", "to": "end" }
        ]
    }));
    runtime.save_definition(tenant, &child).await.unwrap();
    let parent = definition(json!({
        "metadata": { "id": "sdk-parent", "name": "Parent", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "loop", "id": "counter", "name": "Counter",
              "executor_type": "function", "function": "increment",
              "condition": { "condition_type": "count", "max": 3 } },
            { "type": "sub_workflow", "id": "child", "name": "Child", "workflow_id": "sdk-child" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "counter" },
            { "from": "counter", "to": "child" },
            { "from": "child", "to": "end" }
        ]
    }));
    runtime.save_definition(tenant, &parent).await.unwrap();
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-parent".into(),
            version: None,
            input: json!({ "value": 1 }),
            idempotency_key: Some("sdk-parent-1".into()),
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(run.run.status, WorkflowRunStatus::Completed);
    assert_eq!(run.run.output.unwrap()["iterations"], 3);

    // Cancel a paused run.
    let waiter = definition(json!({
        "metadata": { "id": "sdk-waiter", "name": "Waiter" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "wait", "id": "wait", "name": "Wait", "event_type": "manual" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "wait" },
            { "from": "wait", "to": "end" }
        ]
    }));
    runtime.save_definition(tenant, &waiter).await.unwrap();
    let paused = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-waiter".into(),
            version: None,
            input: json!({}),
            idempotency_key: Some("sdk-waiter-1".into()),
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(paused.run.status, WorkflowRunStatus::Paused);
    assert_eq!(
        runtime
            .cancel_run(tenant, paused.run.id)
            .await
            .unwrap()
            .status,
        WorkflowRunStatus::Cancelled
    );
    let cancel_events = runtime
        .list_events(tenant, paused.run.id, 0, 500)
        .await
        .unwrap();
    assert!(
        cancel_events
            .iter()
            .any(|e| e.event_type == "run_cancelled")
    );

    // Recovery continues after persisted completed node runs.
    let recovery = definition(json!({
        "metadata": { "id": "sdk-recover", "name": "Recover", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare", "executor_type": "function", "function": "prepare" },
            { "type": "task", "id": "finish", "name": "Finish", "executor_type": "function", "function": "finish" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "finish" },
            { "from": "finish", "to": "end" }
        ]
    }));
    restarted.save_definition(tenant, &recovery).await.unwrap();
    let now: DateTime<Utc> = Utc::now();
    let run_id = Uuid::now_v7();
    store
        .create_run(&WorkflowRun {
            id: run_id,
            tenant_id: tenant,
            workflow_id: "sdk-recover".into(),
            workflow_version: "1.0.0".into(),
            status: WorkflowRunStatus::Running,
            input: json!({ "amount": 5 }),
            output: None,
            current_node_id: None,
            error: None,
            idempotency_key: Some("sdk-interrupted".into()),
            created_by: None,
            created_at: now,
            started_at: Some(now),
            completed_at: None,
            updated_at: now,
        })
        .await
        .unwrap();
    for (node_id, node_type, output) in [
        ("start", "start", json!({ "amount": 5 })),
        ("prepare", "task", json!({ "amount": 10 })),
    ] {
        store
            .upsert_node_run(&WorkflowNodeRun {
                id: Uuid::now_v7(),
                run_id,
                node_id: node_id.to_string(),
                node_type: node_type.to_string(),
                status: NodeRunStatus::Completed,
                attempt: 1,
                input: json!({ "amount": 5 }),
                output: Some(output),
                error: None,
                started_at: now,
                completed_at: Some(now),
                updated_at: now,
            })
            .await
            .unwrap();
    }
    let recovery_runtime = WorkflowRuntime::new(store.clone() as Arc<dyn WorkflowRuntimeStore>);
    recovery_runtime
        .engine()
        .register_function(
            "finish",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "finished": amount * 2 }))
                })
            }),
        )
        .await;
    assert_eq!(recovery_runtime.recover_runs().await.unwrap(), vec![run_id]);
    let finished = recovery_runtime.get_run(tenant, run_id).await.unwrap();
    assert_eq!(finished.status, WorkflowRunStatus::Completed);
    assert_eq!(finished.output.unwrap(), json!({ "finished": 20 }));

    db.cleanup().await;
}

// ─────────────────────────────────────────────────────────────────────────────
// 4. SQL + governed Tool + metered LlmAgent workflow execution through SDK
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn workflow_sql_tool_and_llm_executor() {
    let Some(db) = WorkflowDb::setup().await else {
        eprintln!("skipping: MOFA_TEST_DATABASE_URL not set");
        return;
    };
    let url = db.url.clone();
    let schema = db.schema.clone();
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("admin connect");
    let table = format!("mofa_sql_task_{}", Uuid::now_v7().simple());
    sqlx::query(&format!(
        "CREATE TABLE public.{table} (id SERIAL PRIMARY KEY, label TEXT NOT NULL, amount BIGINT NOT NULL)"
    ))
    .execute(&admin)
    .await
    .expect("create business table");

    // Enterprise billing for the metered LlmAgent node.
    let ent_store_impl = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect enterprise store in workflow schema");
    ent_store_impl
        .run_migrations()
        .await
        .expect("enterprise migrations");
    let ent_store: Arc<dyn mofa_sdk::enterprise::EnterpriseStore> =
        Arc::new(ent_store_impl.clone());
    let services = Arc::new(EnterpriseServices::new(ent_store.clone()));
    let tenant_record = services
        .identity
        .create_tenant("SDK Workflow Corp", "sdk-workflow-corp", Currency::Cny)
        .await
        .unwrap();
    let tenant = tenant_record.id;
    let user = services
        .identity
        .create_user(tenant, "carol@sdk.test", "Carol", UserRole::TenantAdmin)
        .await
        .unwrap();
    services
        .credits
        .grant(
            tenant,
            CreditOwnerType::Tenant,
            tenant,
            20_000_000,
            "sdk-wf-grant",
            None,
            None,
        )
        .await
        .unwrap();
    setup_pricing(&ent_store).await;
    let budget = BudgetRule::new(
        tenant,
        BudgetScopeType::Tenant,
        tenant.to_string(),
        BudgetPeriod::Daily,
        Some(20_000_000),
        None,
    )
    .unwrap();
    services.budgets.upsert_budget(&budget).await.unwrap();

    // Tenant-scoped PostgreSQL data source.
    let (username, password, host, port, database) =
        parse_pg_url(&url).expect("parse database url");
    let ds_store = PostgresDataSourceStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect data source store");
    ds_store
        .run_migrations()
        .await
        .expect("data source migrations");
    let mut secrets = HashMap::new();
    secrets.insert("sdk:db_password".to_string(), password);
    let ds_service = PostgresDataSourceService::new(
        Arc::new(ds_store),
        Arc::new(MapSecretResolver::new(secrets)),
    );
    let now = Utc::now();
    let ds = ds_service
        .create_data_source(DataSourceRecord {
            id: Uuid::now_v7(),
            tenant_id: tenant,
            name: format!("ds-{table}"),
            kind: DataSourceKind::Postgres,
            host,
            port,
            database,
            username,
            credential_ref: "sdk:db_password".into(),
            ssl_mode: None,
            max_connections: 4,
            statement_timeout_ms: 5_000,
            max_rows: 50,
            allow_write: true,
            enabled: true,
            created_at: now,
            updated_at: now,
        })
        .await
        .unwrap();

    let engine = db.runtime.engine();
    engine.set_sql_executor(Arc::new(ds_service)).await;
    engine.set_enterprise_services(services.clone()).await;

    // Governed tool plugin with outbox/compensation.
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let compensation_calls = Arc::new(AtomicUsize::new(0));
    let compensation_handler = Arc::new(SdkCompensation {
        calls: compensation_calls.clone(),
    });
    let outbox = Arc::new(InMemoryOutboxStore::new());
    let governor = Arc::new(
        ToolGovernor::new(Arc::new(InMemoryIdempotencyStore::new()), outbox.clone())
            .with_approval_provider(Arc::new(SdkApprovalProvider {
                decisions: Mutex::new(VecDeque::new()),
            }))
            .with_compensation("sdk.business.write", compensation_handler),
    );
    let mut plugin = ToolPlugin::new("sdk-wf-tools").with_governor(governor.clone());
    plugin.register_tool(SdkBusinessTool::new(contexts.clone()));
    engine.set_tool_plugin(plugin).await;
    engine.set_governor(governor).await;

    let llm_agent = LLMAgentBuilder::new()
        .with_id("sdk-wf-agent")
        .with_provider(Arc::new(
            MockLLMProvider::new("mock").with_default_response("workflow llm ok"),
        ))
        .with_max_tokens(64)
        .with_billing_services(services.clone(), tenant, Some(user.id))
        .build();
    engine
        .register_llm_agent("sdk-wf-agent", Arc::new(llm_agent))
        .await;

    let data_source_id = ds.id.to_string();
    let insert_sql = format!("INSERT INTO public.{table} (label, amount) VALUES ($1, $2)");
    let select_sql =
        format!("SELECT label, amount FROM public.{table} WHERE label = $1 ORDER BY id");
    let full = definition(json!({
        "metadata": { "id": "sdk-full-loop", "name": "SDK Full Loop", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "write", "name": "Write", "executor_type": "sql",
              "data_source_id": data_source_id, "query": insert_sql,
              "params": ["{{ input.label }}", "{{ input.amount }}"], "mode": "write" },
            { "type": "task", "id": "tool_node", "name": "Tool", "executor_type": "tool",
              "tool": "sdk.business.write", "arguments": { "amount": "{{ input.amount }}" },
              "permissions": ["business:*"], "approval_status": "approved",
              "timeout_ms": 5_000, "outbox_topic": "sdk.business.events" },
            { "type": "task", "id": "read", "name": "Read", "executor_type": "sql",
              "data_source_id": data_source_id, "query": select_sql,
              "params": ["{{ run.input.label }}"], "mode": "read", "max_rows": 10 },
            { "type": "llm_agent", "id": "llm_node", "name": "LLM",
              "agent": { "agent_id": "sdk-wf-agent" },
              "prompt_template": "Summarize {{ input }}" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "write" },
            { "from": "write", "to": "tool_node" },
            { "from": "tool_node", "to": "read" },
            { "from": "read", "to": "llm_node" },
            { "from": "llm_node", "to": "end" }
        ]
    }));
    db.runtime.save_definition(tenant, &full).await.unwrap();
    let run = db
        .runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-full-loop".into(),
            version: None,
            input: json!({ "label": "sdk-alpha", "amount": 42 }),
            idempotency_key: Some("sdk-full-1".into()),
            created_by: Some(user.id),
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(
        run.run.status,
        WorkflowRunStatus::Completed,
        "error: {:?}",
        run.run.error
    );
    let output = run.run.output.unwrap();
    assert_eq!(output, json!("workflow llm ok"));
    let node_runs = db.runtime.list_node_runs(tenant, run.run.id).await.unwrap();
    let read_output = node_runs
        .iter()
        .find(|n| n.node_id == "read")
        .and_then(|n| n.output.clone())
        .expect("read output");
    assert_eq!(read_output["rows"][0]["label"], json!("sdk-alpha"));
    assert_eq!(read_output["rows"][0]["amount"], json!(42));

    let count: (i64,) = sqlx::query_as(&format!(
        "SELECT COUNT(*) FROM public.{table} WHERE label = 'sdk-alpha'"
    ))
    .fetch_one(&admin)
    .await
    .unwrap();
    assert_eq!(count.0, 1);
    {
        let captured = contexts.lock().unwrap();
        assert_eq!(captured.len(), 1);
        let tool_ctx = &captured[0];
        assert_eq!(
            tool_ctx.tenant_id.as_deref(),
            Some(tenant.to_string().as_str())
        );
        assert_eq!(
            tool_ctx.user_id.as_deref(),
            Some(user.id.to_string().as_str())
        );
        assert_eq!(
            tool_ctx.run_id.as_deref(),
            Some(run.run.id.to_string().as_str())
        );
        assert_eq!(tool_ctx.node_id.as_deref(), Some("tool_node"));
        assert_eq!(tool_ctx.task_id.as_deref(), Some("sdk-full-loop"));
        assert_eq!(
            tool_ctx.tool_call_id.as_deref(),
            Some(format!("wf:{}:tool_node:1", run.run.id).as_str())
        );
        assert_eq!(tool_ctx.metadata.get("attempt"), Some(&json!(1)));
        assert_eq!(
            tool_ctx.metadata.get("workflow_id"),
            Some(&json!("sdk-full-loop"))
        );
    }
    assert_eq!(outbox.pending_count(), 1);
    assert_eq!(outbox.snapshot()[0].topic, "sdk.business.events");
    let usage = ent_store
        .list_usage(&UsageFilter {
            tenant_id: Some(tenant),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(usage.len(), 1);
    assert_eq!(usage[0].agent_id.as_deref(), Some("sdk-wf-agent"));
    assert_eq!(
        usage[0].billing_status,
        mofa_sdk::enterprise::BillingStatus::Settled
    );

    // Governed tool failure triggers both governor compensation and workflow
    // on_error compensation routing.
    let failing = definition(json!({
        "metadata": { "id": "sdk-tool-fail", "name": "Tool Failure" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "tool_node", "name": "Tool", "executor_type": "tool",
              "tool_name": "sdk.business.write", "arguments": { "fail": true },
              "permissions": ["business:*"], "approval": "approved",
              "config": { "on_error": "undo" } },
            { "type": "task", "id": "undo", "name": "Undo", "executor_type": "function", "function": "undo" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "tool_node" },
            { "from": "tool_node", "to": "undo" },
            { "from": "undo", "to": "end" }
        ]
    }));
    engine
        .register_function(
            "undo",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "rolled_back": true,
                        "error": ctx.input.get("error").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    db.runtime.save_definition(tenant, &failing).await.unwrap();
    let failed = db
        .runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-tool-fail".into(),
            version: None,
            input: json!({}),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(failed.run.status, WorkflowRunStatus::Completed);
    assert_eq!(failed.run.output.unwrap()["rolled_back"], json!(true));
    assert_eq!(compensation_calls.load(Ordering::SeqCst), 1);

    // Approval rejection surfaces as a failed ToolResult routed to on_error.
    let rejected = definition(json!({
        "metadata": { "id": "sdk-tool-rejected", "name": "Tool Rejected" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "tool_node", "name": "Tool", "executor_type": "tool",
              "tool_name": "sdk.business.write", "permissions": ["*"],
              "approval": "rejected" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "tool_node" },
            { "from": "tool_node", "to": "end" }
        ]
    }));
    db.runtime.save_definition(tenant, &rejected).await.unwrap();
    let run = db
        .runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-tool-rejected".into(),
            version: None,
            input: json!({}),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(run.run.status, WorkflowRunStatus::Failed);
    assert!(run.run.error.unwrap().contains("approval was rejected"));

    // Unregistered LLM agent surfaces an actionable error.
    let missing = definition(json!({
        "metadata": { "id": "sdk-missing-agent", "name": "Missing Agent" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "llm_agent", "id": "agent", "name": "Agent",
              "agent": { "agent_id": "not-registered" } },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "agent" },
            { "from": "agent", "to": "end" }
        ]
    }));
    db.runtime.save_definition(tenant, &missing).await.unwrap();
    let run = db
        .runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id: "sdk-missing-agent".into(),
            version: None,
            input: json!({}),
            idempotency_key: None,
            created_by: None,
            wait: true,
        })
        .await
        .unwrap();
    assert_eq!(run.run.status, WorkflowRunStatus::Failed);
    assert!(
        run.run
            .error
            .unwrap()
            .contains("agent 'not-registered' is not registered")
    );

    // Cleanup business table, enterprise store pool and workflow schema.
    let _ = sqlx::query(&format!("DROP TABLE IF EXISTS public.{table}"))
        .execute(&admin)
        .await;
    admin.close().await;
    ent_store_impl.pool().close().await;
    db.cleanup().await;
}
