//! Enterprise closed-loop example using only `mofa-sdk` (feature `enterprise`).
//!
//! Demonstrates the full business-embedding chain through the SDK facade:
//!
//! 1. Tenant identity, scoped API keys, authentication and audit logs
//! 2. Pricing rules and Credits (grant, hold, settle)
//! 3. Governed tools (permissions, approval, idempotency, outbox, compensation)
//! 4. Metered LLM calls (pricing snapshot, credit deduction, usage records)
//! 5. Durable PostgreSQL workflows with SQL, governed tool and metered LLM nodes
//! 6. Wait/HITL pause and resume on a fresh runtime sharing the same store
//!
//! # Prerequisites
//!
//! PostgreSQL and a connection URL in `MOFA_TEST_DATABASE_URL` or `DATABASE_URL`:
//!
//! ```bash
//! export MOFA_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres
//! cargo run -p enterprise_closed_loop
//! ```
//!
//! The example creates an isolated schema and drops it on completion (when
//! `psql` is available on `PATH`; otherwise it prints the cleanup statement).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use async_trait::async_trait;
use chrono::{Duration, Utc};
use mofa_sdk::data::{
    DataSourceKind, DataSourceRecord, MapSecretResolver, PostgresDataSourceService,
    PostgresDataSourceStore,
};
use mofa_sdk::enterprise::{
    BudgetPeriod, BudgetRule, BudgetScopeType, CreditOwnerType, Currency, EnterpriseServices,
    PostgresEnterpriseStore, PriceRule, UserRole,
};
use mofa_sdk::kernel::{
    AgentResult, CompensationHandler, ToolApprovalDecision, ToolApprovalProvider,
    ToolApprovalRequest, ToolContext,
};
use mofa_sdk::llm::{LLMAgentBuilder, LLMClient, MockLLMProvider};
use mofa_sdk::plugins::{
    InMemoryIdempotencyStore, InMemoryOutboxStore, PluginError, PluginResult, ToolCall,
    ToolDefinition, ToolExecutor, ToolGovernor, ToolPlugin,
};
use mofa_sdk::workflow::{
    PostgresWorkflowRuntimeStore, ResumeRunOptions, StartRunOptions, TaskCallContext, TaskHandler,
    TaskHandlerFuture, WorkflowRunStatus, WorkflowRuntime, WorkflowRuntimeStore,
    parse_definition_document,
};
use serde_json::{Value, json};
use uuid::Uuid;

// ─────────────────────────────────────────────────────────────────────────────
// Demo tool, approval provider and compensation handler
// ─────────────────────────────────────────────────────────────────────────────

struct BusinessWriteTool {
    definition: ToolDefinition,
}

impl BusinessWriteTool {
    fn new() -> Self {
        Self {
            definition: ToolDefinition {
                name: "business.write".to_string(),
                description: "Persist a business record".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": { "amount": { "type": "integer" } },
                    "required": ["amount"]
                }),
                requires_confirmation: true,
            },
        }
    }
}

#[async_trait]
impl ToolExecutor for BusinessWriteTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    async fn execute(&self, arguments: Value) -> PluginResult<Value> {
        if arguments.get("fail").and_then(Value::as_bool) == Some(true) {
            return Err(PluginError::ExecutionFailed(
                "simulated write failure".into(),
            ));
        }
        Ok(json!({
            "written": true,
            "amount": arguments.get("amount").cloned().unwrap_or(Value::Null)
        }))
    }

    fn required_permissions(&self) -> Vec<String> {
        vec!["business:write".to_string()]
    }

    fn requires_confirmation(&self) -> bool {
        true
    }
}

struct ApproveAllProvider;

#[async_trait]
impl ToolApprovalProvider for ApproveAllProvider {
    async fn request_approval(
        &self,
        _request: &ToolApprovalRequest,
    ) -> AgentResult<ToolApprovalDecision> {
        Ok(ToolApprovalDecision::approved(Some("auto-approved".into())))
    }
}

struct CountingCompensation {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl CompensationHandler for CountingCompensation {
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

fn handler<F>(f: F) -> TaskHandler
where
    F: Fn(TaskCallContext) -> TaskHandlerFuture + Send + Sync + 'static,
{
    Arc::new(f)
}

// ─────────────────────────────────────────────────────────────────────────────
// Entry point
// ─────────────────────────────────────────────────────────────────────────────

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    let Some(url) = database_url() else {
        println!(
            "Skipping enterprise_closed_loop: set MOFA_TEST_DATABASE_URL or DATABASE_URL to a PostgreSQL URL."
        );
        return Ok(());
    };

    let (tenant_id, user_id) = run_closed_loop(&url).await?;

    println!("\nEnterprise closed loop finished for tenant {tenant_id} (user {user_id}).");
    Ok(())
}

fn database_url() -> Option<String> {
    ["MOFA_TEST_DATABASE_URL", "DATABASE_URL"]
        .iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|value| !value.trim().is_empty())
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

async fn run_closed_loop(url: &str) -> Result<(Uuid, Uuid)> {
    let run_id = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let schema = format!("mofa_enterprise_example_{}_{}", std::process::id(), run_id);

    // 1. Storage and enterprise services in an isolated schema.
    let enterprise_store = PostgresEnterpriseStore::connect_with_schema(url, &schema)
        .await
        .context("connect enterprise store")?;
    enterprise_store
        .run_migrations()
        .await
        .context("run enterprise migrations")?;
    let enterprise_store = Arc::new(enterprise_store);
    let enterprise_store_dyn: Arc<dyn mofa_sdk::enterprise::EnterpriseStore> =
        enterprise_store.clone();
    let services = Arc::new(EnterpriseServices::new(enterprise_store_dyn));

    // 2. Multi-tenant identity, scoped API key and audit trail.
    let tenant = services
        .identity
        .create_tenant("Demo Corp", format!("demo-corp-{run_id}"), Currency::Cny)
        .await
        .context("create tenant")?;
    let user = services
        .identity
        .create_user(tenant.id, "alice@demo.test", "Alice", UserRole::TenantAdmin)
        .await
        .context("create user")?;
    let issued = services
        .identity
        .create_api_key(
            tenant.id,
            Some(user.id),
            "demo-key",
            vec!["chat:write".into(), "usage:read".into()],
            None,
        )
        .await
        .context("create api key")?;
    let auth_ctx = services
        .identity
        .authenticate(&issued.plaintext_key)
        .await
        .context("authenticate api key")?;
    println!(
        "identity: tenant={} user={} key_prefix={} scopes={:?}",
        tenant.slug,
        user.email,
        &issued.plaintext_key[..9],
        auth_ctx.scopes
    );
    services
        .identity
        .audit(
            Some(tenant.id),
            "tenant_admin",
            Some(user.id),
            "api_key.create",
            "api_key",
            &issued.key.id.to_string(),
            Some(format!("req-{run_id}")),
            None,
            Some(json!({ "name": "demo-key" })),
        )
        .await
        .context("write audit log")?;
    let audit_logs = services
        .store
        .list_audit_logs(Some(tenant.id), 10, 0)
        .await
        .context("list audit logs")?;
    println!("audit: {} recorded action(s)", audit_logs.len());

    // 3. Pricing and Credits.
    services
        .pricing
        .create_credit_rate(Currency::Cny, 1_000_000)
        .await
        .context("create credit rate")?;
    let mut rule = PriceRule::new(
        None,
        "openai",
        "mock-model",
        Currency::Cny,
        1_000_000,
        2_000_000,
        0,
    )
    .context("build price rule")?;
    rule.effective_from = Utc::now() - Duration::hours(1);
    services
        .pricing
        .create_price_rule(rule)
        .await
        .context("create price rule")?;
    let grant = services
        .credits
        .grant(
            tenant.id,
            CreditOwnerType::Tenant,
            tenant.id,
            10_000_000,
            format!("demo-grant-{run_id}"),
            Some("demo".into()),
            Some("welcome credits".into()),
        )
        .await
        .context("grant credits")?;
    let hold = services
        .credits
        .place_hold(
            tenant.id,
            Some(user.id),
            format!("demo-hold-{run_id}"),
            500_000,
            Utc::now() + Duration::minutes(5),
        )
        .await
        .context("place credit hold")?;
    services
        .credits
        .release(hold.id, "demo release")
        .await
        .context("release credit hold")?;
    println!(
        "credits: grant txn={} hold={} released, balance=10_000_000",
        grant.id, hold.id
    );
    services
        .budgets
        .upsert_budget(
            &BudgetRule::new(
                tenant.id,
                BudgetScopeType::Tenant,
                tenant.id.to_string(),
                BudgetPeriod::Daily,
                Some(10_000_000),
                Some(100_000),
            )
            .context("build budget rule")?,
        )
        .await
        .context("upsert budget")?;

    // 4. Governed tool plugin (permissions, approval, idempotency, outbox, compensation).
    let idempotency = Arc::new(InMemoryIdempotencyStore::new());
    let outbox = Arc::new(InMemoryOutboxStore::new());
    let compensation_calls = Arc::new(AtomicUsize::new(0));
    let governor = Arc::new(
        ToolGovernor::new(idempotency.clone(), outbox.clone())
            .with_approval_provider(Arc::new(ApproveAllProvider))
            .with_compensation(
                "business.write",
                Arc::new(CountingCompensation {
                    calls: compensation_calls.clone(),
                }),
            ),
    );
    let mut tool_plugin = ToolPlugin::new("demo-tools").with_governor(governor.clone());
    tool_plugin.register_tool(BusinessWriteTool::new());

    let tool_ctx = ToolContext::new()
        .with_tenant(tenant.id.to_string())
        .with_user(user.id.to_string())
        .with_agent("demo-agent")
        .with_permissions(["business:write"])
        .with_metadata("outbox_topic", json!("business.events"));
    let call = |arguments: Value| ToolCall {
        name: "business.write".into(),
        arguments,
        call_id: format!("demo-call-{run_id}"),
    };
    let denied_ctx = ToolContext::new()
        .with_tenant(tenant.id.to_string())
        .with_user(user.id.to_string())
        .with_agent("demo-agent")
        .with_permissions(["read:only"]);
    let denied = tool_plugin
        .call_tool_with_context(call(json!({ "amount": 10 })), &denied_ctx)
        .await
        .context("permission denied path")?;
    let approved = tool_plugin
        .call_tool_with_context(call(json!({ "amount": 42 })), &tool_ctx)
        .await
        .context("approved tool call")?;
    let failed = tool_plugin
        .call_tool_with_context(
            call(json!({ "amount": 1, "fail": true })),
            &tool_ctx.clone().with_permissions(["business:*"]),
        )
        .await
        .context("failing tool call")?;
    println!(
        "tools: permission_denied={} approved_result={} failed_success={} compensation_calls={} outbox_pending={}",
        !denied.success,
        approved.result,
        failed.success,
        compensation_calls.load(Ordering::SeqCst),
        outbox.pending_count()
    );

    // 5. Metered LLM client + LLM agent sharing the billing services.
    let provider = Arc::new(
        MockLLMProvider::new("mock").with_default_response("Your order has been processed."),
    );
    let client = LLMClient::new(provider.clone()).with_billing_services(
        services.clone(),
        tenant.id,
        Some(user.id),
    );
    let reply = client
        .chat()
        .user("Please process my order")
        .max_tokens(64)
        .send()
        .await
        .context("metered LLM chat")?;
    println!("llm: reply={:?}", reply.content());
    let llm_agent = LLMAgentBuilder::new()
        .with_id("demo-metered-agent")
        .with_provider(provider)
        .with_max_tokens(64)
        .with_billing_services(services.clone(), tenant.id, Some(user.id))
        .build();

    // 6. Tenant-scoped PostgreSQL data source for workflow SQL tasks.
    let (username, password, host, port, database) = parse_pg_url(url)
        .context("parse PostgreSQL URL (expected postgres://user:pass@host:port/db)")?;
    let data_source_store = PostgresDataSourceStore::connect_with_schema(url, &schema)
        .await
        .context("connect data source store")?;
    data_source_store
        .run_migrations()
        .await
        .context("run data source migrations")?;
    let mut secrets = HashMap::new();
    secrets.insert("demo:db_password".to_string(), password);
    let data_source_service = PostgresDataSourceService::new(
        Arc::new(data_source_store),
        Arc::new(MapSecretResolver::new(secrets)),
    );
    let now = Utc::now();
    let data_source = data_source_service
        .create_data_source(DataSourceRecord {
            id: Uuid::now_v7(),
            tenant_id: tenant.id,
            name: format!("demo-ds-{run_id}"),
            kind: DataSourceKind::Postgres,
            host,
            port,
            database,
            username,
            credential_ref: "demo:db_password".into(),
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
        .context("create data source")?;

    // 7. Durable workflow runtime wired with SQL, tools, billing and LLM agents.
    let workflow_store = PostgresWorkflowRuntimeStore::connect_with_schema(url, &schema)
        .await
        .context("connect workflow store")?;
    workflow_store
        .run_migrations()
        .await
        .context("run workflow migrations")?;
    let workflow_store = Arc::new(workflow_store);
    let runtime = WorkflowRuntime::new(workflow_store.clone() as Arc<dyn WorkflowRuntimeStore>);
    let engine = runtime.engine();
    engine.set_sql_executor(Arc::new(data_source_service)).await;
    engine.set_enterprise_services(services.clone()).await;
    engine.set_tool_plugin(tool_plugin).await;
    engine.set_governor(governor).await;
    engine
        .register_llm_agent("demo-metered-agent", Arc::new(llm_agent))
        .await;
    engine
        .register_function(
            "prepare",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    let label = ctx
                        .input
                        .get("label")
                        .and_then(Value::as_str)
                        .unwrap_or("demo");
                    Ok(json!({ "label": label, "amount": amount * 2 }))
                })
            }),
        )
        .await;
    engine
        .register_function(
            "finalize",
            handler(|ctx| {
                Box::pin(async move {
                    Ok(json!({
                        "accepted": true,
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;

    // Workflow DSL combining function, governed tool, SQL and metered LLM nodes.
    let document = serde_json::to_string(&json!({
        "metadata": { "id": "demo-order", "name": "Demo Order", "version": "1.0.0" },
        "config": {
            "input_schema": {
                "type": "object",
                "required": ["label", "amount"],
                "properties": {
                    "label": { "type": "string" },
                    "amount": { "type": "integer" }
                }
            }
        },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare",
              "executor_type": "function", "function": "prepare" },
            { "type": "task", "id": "write_tool", "name": "Business write",
              "executor_type": "tool", "tool_name": "business.write",
              "arguments": { "amount": "{{ input.amount }}" },
              "permissions": ["business:write"],
              "approval": "approved",
              "timeout_ms": 5000,
              "outbox_topic": "business.events" },
            { "type": "task", "id": "load", "name": "Load summary",
              "executor_type": "sql",
              "data_source_id": data_source.id.to_string(),
              "query": "SELECT $1::text AS label, 42::bigint AS amount",
              "params": ["{{ run.input.label }}"],
              "mode": "read",
              "max_rows": 10 },
            { "type": "llm_agent", "id": "summarize", "name": "Summarize",
              "agent": { "agent_id": "demo-metered-agent" },
              "prompt_template": "Summarize {{ input }}" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "write_tool" },
            { "from": "write_tool", "to": "load" },
            { "from": "load", "to": "summarize" },
            { "from": "summarize", "to": "end" }
        ]
    }))?;
    let definition =
        parse_definition_document(&document, Some("json")).context("parse workflow definition")?;
    runtime
        .save_definition(tenant.id, &definition)
        .await
        .context("save workflow definition")?;
    let run = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant.id,
            workflow_id: "demo-order".into(),
            version: None,
            input: json!({ "label": "demo-order-1", "amount": 21 }),
            idempotency_key: Some(format!("demo-run-{run_id}")),
            created_by: Some(user.id),
            wait: true,
        })
        .await
        .context("start workflow run")?;
    anyhow::ensure!(
        run.run.status == WorkflowRunStatus::Completed,
        "workflow failed: {:?}",
        run.run.error
    );
    let node_runs = runtime
        .list_node_runs(tenant.id, run.run.id)
        .await
        .context("list node runs")?;
    let load_output = node_runs
        .iter()
        .find(|node| node.node_id == "load")
        .and_then(|node| node.output.clone())
        .unwrap_or(Value::Null);
    println!(
        "workflow: run={} status={:?} output={:?} sql_row={}",
        run.run.id, run.run.status, run.run.output, load_output
    );

    // 8. Wait/HITL pause and resume after a simulated process restart.
    let approval_document = serde_json::to_string(&json!({
        "metadata": { "id": "demo-approval", "name": "Demo Approval", "version": "1.0.0" },
        "nodes": [
            { "type": "start", "id": "start" },
            { "type": "task", "id": "prepare", "name": "Prepare",
              "executor_type": "function", "function": "prepare" },
            { "type": "wait", "id": "approve", "name": "Manager approval",
              "event_type": "manager.approval" },
            { "type": "task", "id": "finalize", "name": "Finalize",
              "executor_type": "function", "function": "finalize" },
            { "type": "end", "id": "end" }
        ],
        "edges": [
            { "from": "start", "to": "prepare" },
            { "from": "prepare", "to": "approve" },
            { "from": "approve", "to": "finalize" },
            { "from": "finalize", "to": "end" }
        ]
    }))?;
    let approval_definition = parse_definition_document(&approval_document, Some("json"))
        .context("parse approval workflow")?;
    runtime
        .save_definition(tenant.id, &approval_definition)
        .await
        .context("save approval workflow")?;
    let paused = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant.id,
            workflow_id: "demo-approval".into(),
            version: None,
            input: json!({ "label": "approval", "amount": 21 }),
            idempotency_key: Some(format!("demo-approval-{run_id}")),
            created_by: Some(user.id),
            wait: true,
        })
        .await
        .context("start approval workflow")?;
    println!(
        "approval: paused run={} status={:?} waiting_at={:?}",
        paused.run.id, paused.run.status, paused.run.current_node_id
    );

    // A fresh runtime sharing the persistent store represents a process restart.
    let restarted = WorkflowRuntime::new(workflow_store.clone() as Arc<dyn WorkflowRuntimeStore>);
    restarted
        .engine()
        .register_function(
            "prepare",
            handler(|ctx| {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    Ok(json!({ "label": "approval", "amount": amount * 2 }))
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
                        "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                    }))
                })
            }),
        )
        .await;
    let resumed = restarted
        .resume_run(ResumeRunOptions {
            tenant_id: tenant.id,
            run_id: paused.run.id,
            node_id: Some("approve".into()),
            input: json!({ "decision": "approved" }),
        })
        .await
        .context("resume approval workflow")?;
    println!(
        "approval: resumed status={:?} output={:?}",
        resumed.status, resumed.output
    );

    // Usage and outbox summary.
    let usage = services
        .store
        .list_usage(&mofa_sdk::enterprise::UsageFilter {
            tenant_id: Some(tenant.id),
            ..Default::default()
        })
        .await
        .context("list usage records")?;
    println!(
        "usage: {} metered call(s), {} outbox entr(y/ies)",
        usage.len(),
        outbox.pending_count()
    );

    // 9. Cleanup: close pools and drop the isolated schema.
    enterprise_store.pool().close().await;
    workflow_store.pool().close().await;
    drop_schema(url, &schema).await;

    Ok((tenant.id, user.id))
}

async fn drop_schema(url: &str, schema: &str) {
    let sql = format!("DROP SCHEMA IF EXISTS {schema} CASCADE");
    let status = std::process::Command::new("psql")
        .arg(url)
        .arg("-v")
        .arg("ON_ERROR_STOP=1")
        .arg("-c")
        .arg(&sql)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => println!("cleanup: dropped schema `{schema}`"),
        _ => println!("cleanup: run `{sql}` to remove the example schema `{schema}`"),
    }
}
