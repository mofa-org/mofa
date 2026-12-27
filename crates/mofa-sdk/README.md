# MoFA SDK

MoFA (Modular Framework for Agents) SDK - A standard development toolkit for building AI agents with Rust.

## Architecture

```
mofa-sdk (标准 API 层 - SDK)
    ↓
├── mofa-kernel (微内核核心)
├── mofa-runtime (运行时)
├── mofa-foundation (业务逻辑)
└── mofa-plugins (插件系统)
```

## Public Modules

- `kernel`: core abstractions from `mofa-kernel` (including `ToolContext` and tool governance contracts)
- `runtime`: lifecycle and execution runtime
- `agent`: foundation agent building blocks
- `llm`: LLM integration, metered billing hooks and helpers
- `plugins`: plugin system, `ToolPlugin` and tool governance (`ToolGovernor`, idempotency/outbox/compensation)
- `data`: tenant-scoped data sources, secret resolvers and SQL execution (requires `workflow-runtime` or `enterprise`)
- `workflow`: workflow engine, DSL parser and durable runtime contracts; with `workflow-runtime`/`enterprise` also `WorkflowRuntime`, `PostgresWorkflowRuntimeStore` and `WorkflowExecutionEngine`
- `enterprise`: enterprise billing closed loop — identity/API keys, pricing, credits, budgets, plans, statements and recharge (requires `enterprise` feature)
- `persistence`: persistence stores and plugins
- `messaging`: message bus and contracts
- `secretary`: secretary agent pattern
- `collaboration`: multi-agent collaboration protocols
- `coordination`: scheduling and coordination utilities
- `prompt`: prompt templates and composition
- `config`: global config facade (kernel/runtime/foundation)
- `skills`: progressive disclosure skills system
- `prelude`: common imports for quick start

## Installation

Add this to your `Cargo.toml`:

```toml
[dependencies]
mofa-sdk = "0.1"
```

### Optional Features

```toml
# With persistence support (database backends)
mofa-sdk = { version = "0.1", features = ["persistence-sqlite"] }
mofa-sdk = { version = "0.1", features = ["persistence-postgres"] }

# With monitoring support
mofa-sdk = { version = "0.1", features = ["monitoring"] }

# With durable PostgreSQL workflow runtime + SQL/data source execution
mofa-sdk = { version = "0.1", features = ["workflow-runtime"] }

# Full enterprise closed loop: identity, pricing, credits, budgets,
# billing/recharge, data sources and durable workflows
mofa-sdk = { version = "0.1", features = ["enterprise"] }

# For cross-language bindings (Python, Kotlin, Swift, Java, Go)
# Use mofa-ffi instead - see below
```

## Quick Start

### Basic Agent

```rust
use mofa_sdk::kernel::{
    AgentCapabilities, AgentCapabilitiesBuilder, AgentContext, AgentInput, AgentOutput,
    AgentResult, AgentState, MoFAAgent,
};
use mofa_sdk::runtime::run_agents;
use async_trait::async_trait;

struct MyAgent {
    id: String,
    name: String,
    caps: AgentCapabilities,
    state: AgentState,
}

impl MyAgent {
    fn new(id: &str, name: &str) -> Self {
        Self {
            id: id.to_string(),
            name: name.to_string(),
            caps: AgentCapabilitiesBuilder::new().build(),
            state: AgentState::Created,
        }
    }
}

#[async_trait]
impl MoFAAgent for MyAgent {
    fn id(&self) -> &str { &self.id }
    fn name(&self) -> &str { &self.name }
    fn capabilities(&self) -> &AgentCapabilities { &self.caps }

    async fn initialize(&mut self, _ctx: &AgentContext) -> AgentResult<()> {
        self.state = AgentState::Ready;
        Ok(())
    }

    async fn execute(&mut self, _input: AgentInput, _ctx: &AgentContext) -> AgentResult<AgentOutput> {
        Ok(AgentOutput::text("Hello from MyAgent"))
    }

    async fn shutdown(&mut self) -> AgentResult<()> {
        self.state = AgentState::Shutdown;
        Ok(())
    }

    fn state(&self) -> AgentState { self.state.clone() }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let agent = MyAgent::new("agent-001", "MyAgent");
    let outputs = run_agents(agent, vec![AgentInput::text("Hello")]).await?;
    println!("{}", outputs[0].to_text());
    Ok(())
}
```

### Batch Execution

```rust
use mofa_sdk::kernel::AgentInput;
use mofa_sdk::runtime::run_agents;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let agent = MyAgent::new("agent-002", "BatchAgent");
    let inputs = vec![
        AgentInput::text("task-1"),
        AgentInput::text("task-2"),
    ];
    let outputs = run_agents(agent, inputs).await?;
    for output in outputs {
        println!("{}", output.to_text());
    }
    Ok(())
}
```

### LLM Agent (Recommended)

Use the built-in LLMAgent for quick LLM interactions:

```rust
use mofa_sdk::llm::LLMAgentBuilder;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Create from environment (OPENAI_API_KEY)
    let agent = LLMAgentBuilder::from_env()?
        .with_id("my-agent")
        .with_system_prompt("You are a helpful assistant.")
        .build();

    // Simple Q&A
    let response = agent.ask("What is Rust?").await?;
    info!("{}", response);

    // Multi-turn chat
    let r1 = agent.chat("My name is Alice.").await?;
    let r2 = agent.chat("What's my name?").await?;  // Remembers context

    Ok(())
}
```

### Load Agent from Configuration File

```rust
use mofa_sdk::llm::agent_from_config;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Load from agent.yml
    let agent = agent_from_config("agent.yml")?;

    let response = agent.ask("Hello!").await?;
    info!("{}", response);

    Ok(())
}
```

### Enterprise Billing Closed Loop (SDK Only)

Enable the `enterprise` feature to use the full chain through `mofa-sdk` alone:

```rust
use std::sync::Arc;
use chrono::{Duration, Utc};
use mofa_sdk::enterprise::{
    CreditOwnerType, Currency, EnterpriseServices, PostgresEnterpriseStore, PriceRule, UserRole,
    UsageFilter,
};
use mofa_sdk::llm::LLMClient;

let store = PostgresEnterpriseStore::connect(&database_url).await?;
store.run_migrations().await?;
let services = Arc::new(EnterpriseServices::new(Arc::new(store.clone())));

// Identity: tenant, user, scoped API keys and audit logs.
let tenant = services.identity
    .create_tenant("Acme", "acme", Currency::Cny)
    .await?;
let user = services.identity
    .create_user(tenant.id, "alice@acme.test", "Alice", UserRole::TenantAdmin)
    .await?;
let issued = services.identity
    .create_api_key(tenant.id, Some(user.id), "laptop", vec!["chat:write".into()], None)
    .await?;
let auth_ctx = services.identity.authenticate(&issued.plaintext_key).await?;
assert_eq!(auth_ctx.tenant_id, tenant.id);

// Pricing rules, credit conversion rate and prepaid credits.
services.pricing.create_credit_rate(Currency::Cny, 1_000_000).await?;
let mut rule = PriceRule::new(None, "openai", "gpt-4o", Currency::Cny, 3_000_000, 4_000_000, 0)?;
rule.effective_from = Utc::now() - Duration::hours(1);
services.pricing.create_price_rule(rule).await?;
services.credits
    .grant(tenant.id, CreditOwnerType::Tenant, tenant.id, 10_000_000, "welcome", None, None)
    .await?;

// Every LLM call holds credits before the request, then settles usage.
let client = LLMClient::new(provider)
    .with_billing_services(services.clone(), tenant.id, Some(user.id));
let response = client.chat().user("hello").max_tokens(256).send().await?;
let usage = services.store
    .list_usage(&UsageFilter { tenant_id: Some(tenant.id), ..Default::default() })
    .await?;
```

`LLMAgentBuilder::with_billing_services(services, tenant_id, user_id)` applies the
same metering to agents. Credits can be managed with `CreditService` (`place_hold`,
`settle`, `release`, `fail_call`, `expire_holds`, `adjust`); budgets with
`BudgetService` (`upsert_budget`, `check_budget`); and quotas/reporting with
`QuotaService::summary` / `exceeded`.

### Durable Workflows and Governed Tools

With `workflow-runtime` (enabled automatically by `enterprise`), the SDK exposes
the PostgreSQL-backed runtime and injectable executors:

```rust
use std::sync::Arc;
use mofa_sdk::data::{MapSecretResolver, PostgresDataSourceService, PostgresDataSourceStore};
use mofa_sdk::plugins::{
    InMemoryIdempotencyStore, InMemoryOutboxStore, ToolGovernor, ToolPlugin,
};
use mofa_sdk::workflow::{
    PostgresWorkflowRuntimeStore, StartRunOptions, WorkflowRuntime, WorkflowRuntimeStore,
};

let workflow_store = Arc::new(PostgresWorkflowRuntimeStore::connect(&database_url).await?);
workflow_store.run_migrations().await?;
let runtime = WorkflowRuntime::new(workflow_store as Arc<dyn WorkflowRuntimeStore>);
let engine = runtime.engine();

// Wire SQL execution, governed tools, metered LLM agents and billing.
engine.set_sql_executor(Arc::new(data_source_service)).await;
engine.set_tool_plugin(tool_plugin).await;
engine.set_governor(governor).await;
engine.set_enterprise_services(services.clone()).await;
engine.register_llm_agent("metered-agent", Arc::new(metered_agent)).await;
engine.register_function("prepare", task_handler).await;

// Versioned definitions + idempotent runs.
let saved = runtime.save_definition(tenant.id, &definition).await?;
let run = runtime.start_run(StartRunOptions {
    tenant_id: tenant.id,
    workflow_id: "order-flow".into(),
    version: None,
    input: serde_json::json!({ "order_id": "A-1", "amount": 42 }),
    idempotency_key: Some("order-A-1".into()),
    created_by: Some(user.id),
    wait: true,
})
.await?;
```

Runs persist node runs, checkpoints and ordered events. Use `resume_run` for
Wait/HITL pause/resume, `replay_run`, `cancel_run`, `recover_runs`,
`list_events`, `list_node_runs`, `save_definition` / `activate_version` /
`list_versions` for version switching. `ToolPlugin::call_tool_with_context`
accepts a `ToolContext` with tenant/user/run/node, permissions, approval status,
idempotency key, deadline and outbox metadata; `ToolGovernor` enforces
permissions, approvals, timeouts, idempotent replay, outbox emission and
compensation.

#### DSL Task Executor Fields

Workflow definitions can be written in YAML, TOML or JSON
(`parse_definition_document`). Tool and SQL task nodes accept:

```yaml
nodes:
  - type: task
    id: charge
    executor_type: tool
    tool_name: billing.charge       # alias: tool
    arguments:
      amount: "{{ input.amount }}"  # template-rendered from node input
    permissions: ["billing:write"]  # ToolContext permissions; supports "*" and "prefix:*"
    approval: approved              # alias: approval_status (approved|rejected|pending|not_required)
    timeout_ms: 5000                # per-call deadline (must be > 0)
    outbox_topic: billing.events    # enqueue an outbox entry after success

  - type: task
    id: load
    executor_type: sql
    data_source_id: "<data-source-uuid>"
    query: "SELECT label, amount FROM orders WHERE label = $1"
    params: ["{{ run.input.label }}"] # template-rendered positional ($1, $2, ...) params
    mode: read                       # read (default) | write
    max_rows: 50
    timeout_ms: 5000
```

`mode: write` requires a write-enabled data source and assigns the node
idempotency key `wf:{run_id}:{node_id}`. Task nodes also support
`executor_type: function` (`function: <registered name>`), `http`, `script`
and node config `on_error: <compensation_node_id>` for failure routing plus
`retry_policy`. Workflows support `start`, `end`, `task`, `llm_agent`
(`agent: { agent_id: ... }`), `wait` (`event_type`), `loop`, `parallel`,
`join` (`wait_for`), `sub_workflow` and `transform` nodes.

A complete runnable SDK-only example lives in
[`examples/enterprise_closed_loop`](../../examples/enterprise_closed_loop):

```bash
cd examples
MOFA_TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:5432/postgres \
  cargo run -p enterprise_closed_loop
```

## Cross-Language Bindings

For Python, Kotlin, Swift, Java, and Go bindings, use the **[mofa-ffi](../mofa-ffi)** crate:

```toml
[dependencies]
mofa-ffi = { version = "0.1", features = ["uniffi"] }
```

See [mofa-ffi/README.md](../mofa-ffi/README.md) for detailed usage instructions.

## Features

| Feature | Description |
|---------|-------------|
| `persistence-postgres` | PostgreSQL persistence backend |
| `persistence-mysql` | MySQL persistence backend |
| `persistence-sqlite` | SQLite persistence backend |
| `monitoring` | Enable monitoring and observability |
| `workflow-runtime` | Durable PostgreSQL workflow runtime, SQL/data source execution and workflow DSL runtime |
| `enterprise` | Enterprise billing closed loop (identity, pricing, credits, budgets, billing/recharge); enables `workflow-runtime` and data sources |

## Configuration File Format (agent.yml)

```yaml
agent:
  id: "my-agent-001"
  name: "My LLM Agent"
  description: "A helpful assistant"

llm:
  provider: openai  # openai, ollama, azure, compatible
  model: gpt-4o
  api_key: ${OPENAI_API_KEY}  # Environment variable reference
  temperature: 0.7
  max_tokens: 4096
  system_prompt: |
    You are a helpful AI assistant.
```

## Documentation

- [API Documentation](https://docs.rs/mofa-sdk)
- [GitHub Repository](https://github.com/mofa-org/mofa)

## License

Licensed under either of Apache License, Version 2.0 or MIT license at your option.
