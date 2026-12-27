# MoFA Agent Framework

[English](README.md) | [简体中文](README_cn.md)

<p align="center">
    <img src="docs/images/mofa-logo.png" width="30%"/>
</p>


<div align="center">
  <a href="https://crates.io/crates/mofa-sdk">
    <img src="https://img.shields.io/crates/v/mofa-sdk.svg" alt="crates.io"/>
  </a>
  <a href="https://pypi.org/project/mofa-core/">
    <img src="https://img.shields.io/pypi/v/mofa-core.svg" alt="PyPI"/>
  </a>
  <a href="https://github.com/mofa-org/mofa/blob/main/LICENSE">
    <img src="https://img.shields.io/github/license/mofa-org/mofa" alt="License"/>
  </a>
  <a href="https://docs.rs/mofa-sdk">
    <img src="https://img.shields.io/badge/built_with-Rust-dca282.svg?logo=rust" alt="docs"/>
  </a>
  <a href="https://github.com/mofa-org/mofa/stargazers">
    <img src="https://img.shields.io/github/stars/mofa-org/mofa" alt="GitHub Stars"/>
  </a>
  <a href="https://discord.com/invite/hKJZzDMMm9">
    <img src="https://img.shields.io/discord/1345678901234567890?color=5865F2&logo=discord&logoColor=white&label=Discord" alt="Discord"/>
  </a>
  <a href="https://docs.rs/mofa-sdk">
    <img src="https://img.shields.io/docsrs/mofa-sdk" alt="docs.rs"/>
  </a>
</div>

<h2 align="center">
  <a href="https://mofa.ai/">Website</a>
  |
  <a href="https://mofa.ai/docs/0overview/">Quick Start</a>
  |
  <a href="https://github.com/mofa-org/mofa">GitHub</a>
  |
  <a href="https://hackathon.mofa.ai/">Hackathon</a>
  |
  <a href="https://discord.com/invite/hKJZzDMMm9">Community</a>
</h2>

<p align="center">
 <img src="https://img.shields.io/badge/Performance-Extreme-red?style=for-the-badge" />
 <img src="https://img.shields.io/badge/Extensibility-Unlimited-orange?style=for-the-badge" />
 <img src="https://img.shields.io/badge/Languages-Multi_platform-yellow?style=for-the-badge" />
 <img src="https://img.shields.io/badge/Runtime-Programmable-green?style=for-the-badge" />
 <img src="https://img.shields.io/badge/Enterprise-Billing_Pipeline-blue?style=for-the-badge" />
</p>

## 📋 Table of Contents

- [Overview](#overview)
- [Enterprise-Grade LLM Infrastructure](#enterprise-grade-llm-infrastructure)
- [Why MoFA?](#why-mofa)
- [Core Architecture](#core-architecture)
- [Core Features](#core-features)
- [Quick Start](#quick-start)
- [Roadmap](#roadmap)
- [Ecosystem & Related Repos](#-ecosystem--related-repos)
- [Documentation](#documentation)
- [Security](#security)
- [Contributing](#contributing)
- [Community](#community)
- [License](#license)

## Overview
MoFA (Modular Framework for Agents) is enterprise-grade LLM infrastructure.
Enterprises use MoFA to deliver agent capabilities for business AI integration, while MoFA runs the complete chain underneath: **agent runtime → token metering & audit → credits → billing → recharge** — not just another agent framework, and not a token relay.

It is also the first production-grade framework to achieve **"write once, run everywhere"** across languages, built for **extreme performance, boundless extensibility, and runtime programmability**.
Through its revolutionary microkernel architecture and innovative **dual-layer plugin system** (compile-time + runtime), MoFA strikes the elusive balance between raw performance and dynamic flexibility.

What Sets MoFA Apart:</br>
✅ **Enterprise LLM Infrastructure**: The complete chain — agents, token audit, credits, billing & recharge</br>
✅ **Rust Core + UniFFI**: Blazing performance with native multi-language interoperability</br>
✅ **Dual-Layer Plugins**: Zero-cost compile-time extensions meet hot-swappable runtime scripts</br>
✅ **Microkernel Architecture**: Clean separation of concerns, effortless to extend</br>
✅ **Cloud-Native by Design**: First-class support for distributed deployments</br>

## Enterprise-Grade LLM Infrastructure

MoFA targets enterprises that deliver agent capabilities to their own users — business AI integration as a product.
Rather than stitching together an agent framework, a metering layer, a billing system, and a payment provider, an enterprise runs MoFA as the single piece of infrastructure that owns the whole chain:

```mermaid
flowchart LR
    U["End Users"] -->|requests| A["Agent Runtime<br>agents · workflows · tools"]
    A -->|every LLM call| M["Token Metering & Audit<br>per user / per tenant"]
    M --> P["Platform Pricing<br>token price configured in DB"]
    P --> C["Credits & Balance<br>conversion + real-time deduction"]
    C --> B["Plans & Billing"]
    R["Recharge & Payment"] --> U
    B -.->|top-up| R
```

**Already in the codebase:**

- Per-call token accounting persisted to PostgreSQL / MySQL / SQLite, with `user_id` / `tenant_id` attribution and full cost breakdown
- Model pricing registry (per-model token prices) with a cost summary dashboard (`/costs/summary`)
- Session / daily budget enforcement and quota control on every LLM call
- Prometheus token metrics and an OpenAI-compatible gateway API

**Enterprise billing closed loop (enable `enterprise` feature):**

- Multi-tenant identity, per-user/tenant API keys with scoped authentication and audit logs
- PostgreSQL-backed pricing rules and credit conversion rates, with price snapshots stored per usage record
- Tenant and end-user credit accounts (prepaid / then-tenant / tenant-pool modes) with idempotent hold → settle → release
- Persistent budgets, plans, subscriptions, statements, invoicing and usage reports
- Recharge packages, orders, Alipay / WeChat Pay channels, signed webhooks, refunds and reconciliation
- Gateway HTTP API under `/api/v1/admin/*`, `/api/v1/credits/*`, `/api/v1/recharge/*`, `/api/v1/subscriptions*` and `/api/v1/payments/webhooks/{channel}`

**Business integration (agents embedded in business systems):**

- Tenant data source connectors (PostgreSQL transactions, read-only mode, row limits, statement timeouts, schema introspection, idempotent writes)
- Executable workflow DSL (YAML / TOML / JSON) with JSON Schema validation, templates, loops, parallel/join/sub-workflow nodes, LLM / SQL / HTTP / tool executors and failure/compensation routes
- Durable PostgreSQL workflow runtime: versioned definitions, idempotent run keys, wait/HITL pause & resume, cancellation, node checkpoints/events and run replay
- Tool execution governance: `ToolContext` propagation, permission/HITL gates, idempotency/outbox/compensation, Postgres and MCP HTTP tool adapters, OpenAI JSON Schema structured outputs
- Stable OpenAPI 3.1 contract at `GET /api/v1/openapi.json`, plus dependency-free [Python](sdk/python/README.md) and [Java](sdk/java/README.md) gateway SDKs and UniFFI `WorkflowRuntimeService` bindings
- Quota checks, audit log filtering (action/resource/actor/time), enterprise cost views in the monitoring dashboard

### MoFA vs Token Relay Stations

A token relay station resells upstream API quotas. MoFA is the infrastructure your product is built on:

| Dimension | MoFA Infrastructure | Token Relay Station |
|---|---|---|
| **Positioning** | Business AI infrastructure | API quota reseller |
| **Agent capabilities** | Full agent framework, workflows, dual-layer plugins | Request forwarding only |
| **Metering** | Per-call, per-user / per-tenant, auditable | Aggregate quota counting |
| **Monetization** | Credits, plans, billing & recharge for end users | Prepaid quota for developers |
| **Extensibility** | Runtime-programmable (Rhai + Rust/WASM plugins) | None |
| **Deployment** | Self-hosted, cloud-native, edge-ready | SaaS only |

## Why MoFA?

### **Performance**

- Zero-cost abstractions in Rust
- Memory safety without garbage collection
- Orders of magnitude faster than Python-based frameworks

### **Polyglot by Design**

- Auto-generated bindings for Python, Java, Go, Kotlin, Swift via UniFFI
- Call Rust core logic natively from any supported language
- Near-zero overhead compared to traditional FFI

### **Runtime Programmability**

- Embedded Rhai scripting engine
- Hot-reload business logic without recompilation
- Runtime configuration and rule adjustments
- User-defined extensions on the fly

### **Dual-Layer Plugin Architecture**

- **Compile-time plugins**: Extreme performance, native integration
- **Runtime plugins**: Dynamic loading, instant effect
- Support plugin hot loading and version management

### **Actor-Model Concurrency**

- Isolated agent processes via Ractor
- Message-passing architecture
- Battle-tested for high-concurrency workloads

## Core Architecture

### Microkernel + Dual-Layer Plugin System

MoFA adopts a **layered microkernel architecture**, achieving extreme extensibility through a **dual-layer plugin system**:

```mermaid
block-beta
    columns 1
    block:business["🧩 Business Layer"]
        A["User-defined Agents, Workflows, Rules"]
    end
    space
    block:runtime["⚡ Runtime Plugin Layer (Rhai Scripts)"]
        B["Dynamic tool registration"]
        C["Rule engine & Scripts"]
        D["Hot-load logic"]
    end
    space
    block:compile["🔧 Compile-time Plugin Layer (Rust/WASM)"]
        E["LLM plugins"]
        F["Tool plugins"]
        G["Storage & Protocol"]
    end
    space
    block:kernel["🏗️ Microkernel (mofa-kernel)"]
        H["Lifecycle management"]
        I["Metadata & Communication"]
        J["Task scheduling"]
    end

    business --> runtime
    runtime --> compile
    compile --> kernel
```

#### Advantages of Dual-Layer Plugin System

**Compile-time Plugins (Rust/WASM)**

- Extreme performance, zero runtime overhead
- Type safety, compile-time error checking
- Support complex system calls and native integration
- WASM sandbox provides secure isolation

**Runtime Plugins (Rhai Scripts)**

- No recompilation needed, instant effect
- Business logic hot updates
- User-defined extensions
- Secure sandbox execution with configurable resource limits

**Combined Power**

- Use Rust plugins for performance-critical paths (e.g., LLM inference, data processing)
- Use Rhai scripts for business logic (e.g., rule engines, workflow orchestration)
- Seamless interoperability between both, covering 99% of extension scenarios

## Core Features

### 1. Microkernel Architecture
MoFA adopts a **layered microkernel architecture** with `mofa-kernel` at its core. All other features (including plugin system, LLM capabilities, multi-agent collaboration, etc.) are built as modular components on top of the microkernel.

#### Core Design Principles
- **Core Simplicity**: The microkernel contains only the most basic functions: agent lifecycle management, metadata system, and dynamic management
- **High Extensibility**: All advanced features are extended through modular components and plugins, keeping the kernel stable
- **Loose Coupling**: Components communicate through standardized interfaces, easy to replace and upgrade

#### Integration with Plugin System
- The plugin system is developed based on the `Plugin` interface of the microkernel. All plugins (including LLM plugins, tool plugins, etc.) are integrated through the `AgentPlugin` standard interface
- The microkernel provides plugin registration center and lifecycle management, supporting plugin hot loading and version control
- LLM capabilities are implemented through `LLMPlugin`, encapsulating LLM providers as plugins compliant with microkernel specifications

#### Integration with LLM
- LLM exists as a plugin component of the microkernel, providing standard LLM access capabilities through the `LLMCapability` interface
- All agent collaboration patterns (chain, parallel, debate, etc.) are built on the microkernel's workflow engine and interact with LLMs through standardized LLM plugin interfaces
- Secretary mode is also implemented based on the microkernel's A2A communication protocol and task scheduling system

### 2. Dual-Layer Plugins
- **Compile-time plugins**: Extreme performance, native integration
- **Runtime plugins**: Dynamic loading, instant effect
- Seamless collaboration between both, covering all scenarios

### 3. Agent Coordination
- **Priority Scheduling**: Task scheduling system based on priority levels
- **Communication Bus**: Built-in inter-agent communication bus
- **Workflow Engine**: Visual workflow builder and executor

### 4. LLM and AI Capabilities
- **LLM Abstraction Layer**: Standardized LLM integration interface
- **OpenAI Support**: Built-in OpenAI API integration
- **ReAct Pattern**: Agent framework based on reasoning and action
- **Multi-Agent Collaboration**: LLM-driven agent coordination, supporting multiple collaboration modes:
  - **Request-Response**: One-to-one deterministic tasks with synchronous replies
  - **Publish-Subscribe**: One-to-many broadcast tasks with multiple receivers
  - **Consensus**: Multi-round negotiation and voting for decision-making
  - **Debate**: Agents alternate speaking to iteratively refine results
  - **Parallel**: Simultaneous execution with automatic result aggregation
  - **Sequential**: Pipeline execution where output flows to the next agent
  - **Custom**: User-defined modes interpreted by the LLM
- **Secretary Mode**: Provides end-to-end task closed-loop management, including 5 core phases: receive ideas → record todos, clarify requirements → convert to project documents, schedule dispatch → call execution agents, monitor feedback → push key decisions to humans, acceptance report → update todos
  </br>**Features**:
    - 🧠 Autonomous task planning and decomposition
    - 🔄 Intelligent agent scheduling and orchestration
    - 👤 Human intervention at key nodes
    - 📊 Full process observability and traceability
    - 🔁 Closed-loop feedback and continuous optimization

### 5. Gateway & Distributed Control Plane
- **HTTP Proxy**: Server-side proxy for mofa-local-llm with OpenAI-compatible API
- **Health Checking**: Automatic backend health monitoring and circuit breakers
- **Load Balancing**: Round-robin, least-connections, weighted, and random algorithms
- **Rate Limiting**: Token bucket and sliding window strategies
- **Distributed Consensus**: Raft-based consensus for cluster coordination
- **Observability**: Prometheus metrics, OpenTelemetry tracing, structured logging

### 6. Persistence Layer
- **Multiple Backends**: Support PostgreSQL, MySQL, and SQLite
- **Session Management**: Persistent agent session storage
- **Memory System**: Stateful agent memory management

### 7. Monitoring & Observability
- **Dashboard**: Built-in web dashboard with real-time metrics
- **Metrics System**: Prometheus-compatible metrics system
- **Tracing Framework**: Distributed tracing system

### 8. Rhai Script Engine

MoFA integrates the [Rhai](https://github.com/rhaiscript/rhai) embedded scripting language, providing **runtime programmability** without recompilation.

#### Script Engine Core
- **Safe Sandbox Execution**: Configurable operation limits, call stack depth, loop control
- **Script Compilation Cache**: Pre-compile scripts for improved repeated execution performance
- **Rich Built-in Functions**: String manipulation, math functions, JSON processing, time utilities
- **Bidirectional JSON Conversion**: Seamless conversion between JSON and Rhai Dynamic types

#### Scripted Workflow Nodes
- **Script Task Nodes**: Execute business logic via scripts
- **Script Condition Nodes**: Dynamic branch decisions
- **Script Transform Nodes**: Data format transformation
- **YAML/JSON Workflow Loading**: Define workflows through configuration files

#### Dynamic Tool System
- **Script-based Tool Definition**: Register tools at runtime
- **Parameter Validation**: Type checking, range validation, enum constraints
- **Auto JSON Schema Generation**: Compatible with LLM Function Calling
- **Hot Loading**: Dynamically load tools from directories

#### Rule Engine
- **Priority Rules**: Critical > High > Normal > Low
- **Multiple Match Modes**: First match, all match, ordered match
- **Composite Actions**: Set variables, trigger events, goto rules
- **Rule Group Management**: Support default fallback actions

#### Typical Application Scenarios
| Scenario | Description |
|----------|-------------|
| **Dynamic Business Rules** | Discount strategies, content moderation rules, no redeployment needed |
| **Configurable Workflows** | User-defined data processing pipelines |
| **LLM Tool Extensions** | Register new tools at runtime for LLM calls |
| **A/B Testing** | Control experiment logic through scripts |
| **Expression Evaluation** | Dynamic condition checking, formula calculation |

## Roadmap

### Short-term Goals
- [ ] Complete distributed tracing implementation
- [ ] Python binding generation
- [ ] More LLM provider integrations

### Long-term Goals
- [ ] Visual workflow designer UI
- [ ] Cloud-native deployment support
- [ ] Advanced agent coordination algorithms
- [ ] Agent platform
- [ ] Multi-agent collaboration standard protocol
- [ ] Cross-platform mobile support
- [ ] Evolve into agent operating system

### Enterprise Track
- [x] Multi-tenant user system & authentication (user/tenant entities, per-user API keys, gateway auth)
- [x] Durable usage→cost ledger (persistent budgets & quotas, tenant attribution)
- [x] Token audit & reporting (per-tenant/per-user queries, admin APIs, dashboard views)
- [x] Credits system (DB-configured token pricing → credits conversion, balance accounts, real-time deduction)
- [x] Plans, billing & invoicing (credit packages, statements, tenant cost allocation)
- [x] Recharge & payment channels (top-up flow, balance transaction history)

## Quick Start

### Installation

Add MoFA to your Cargo.toml:

```toml
[dependencies]
mofa-sdk = "0.1.0"
```

See [Quick Start](/docs/QuickStart.md) for the full guide!

### Business Integration SDK (Closed Loop)

Enable `enterprise` to run the complete metering → credits → billing → agent chain through `mofa-sdk` alone:

```toml
[dependencies]
mofa-sdk = { version = "0.1", features = ["enterprise"] }
```

```rust
use std::sync::Arc;
use chrono::{Duration, Utc};
use mofa_sdk::enterprise::{
    CreditOwnerType, Currency, EnterpriseServices, PostgresEnterpriseStore, PriceRule, UserRole,
};
use mofa_sdk::llm::LLMClient;
use mofa_sdk::workflow::{
    PostgresWorkflowRuntimeStore, StartRunOptions, WorkflowRuntime, WorkflowRuntimeStore,
};

let store = PostgresEnterpriseStore::connect(&database_url).await?;
store.run_migrations().await?;
let services = Arc::new(EnterpriseServices::new(Arc::new(store.clone())));

let tenant = services.identity.create_tenant("Acme", "acme", Currency::Cny).await?;
let user = services.identity
    .create_user(tenant.id, "alice@acme.test", "Alice", UserRole::TenantAdmin)
    .await?;
let issued = services.identity
    .create_api_key(tenant.id, Some(user.id), "laptop", vec!["chat:write".into()], None)
    .await?;
let auth_ctx = services.identity.authenticate(&issued.plaintext_key).await?;

services.pricing.create_credit_rate(Currency::Cny, 1_000_000).await?;
let mut rule = PriceRule::new(None, "openai", "gpt-4o", Currency::Cny, 3_000_000, 4_000_000, 0)?;
rule.effective_from = Utc::now() - Duration::hours(1);
services.pricing.create_price_rule(rule).await?;
services.credits.grant(tenant.id, CreditOwnerType::Tenant, tenant.id, 10_000_000, "welcome", None, None).await?;

let llm = LLMClient::new(provider).with_billing_services(services.clone(), tenant.id, Some(user.id));
let reply = llm.chat().user("hello").max_tokens(256).send().await?;

let workflow_store = Arc::new(PostgresWorkflowRuntimeStore::connect(&database_url).await?);
workflow_store.run_migrations().await?;
let runtime = WorkflowRuntime::new(workflow_store as Arc<dyn WorkflowRuntimeStore>);
let engine = runtime.engine();
engine.set_enterprise_services(services.clone()).await;
engine.set_sql_executor(Arc::new(data_source_service)).await;
engine.set_tool_plugin(tool_plugin).await;
engine.set_governor(governor).await;
engine.register_llm_agent("metered-agent", Arc::new(metered_agent)).await;

let saved = runtime.save_definition(tenant.id, &definition).await?;
let run = runtime.start_run(StartRunOptions {
    tenant_id: tenant.id,
    workflow_id: "order-flow".into(),
    version: None,
    input: serde_json::json!({ "order_id": "A-1", "amount": 42 }),
    idempotency_key: Some("order-A-1".into()),
    created_by: Some(user.id),
    wait: true,
}).await?;
```

`WorkflowRuntime` supports versioned definitions, idempotent run keys, Wait/HITL `resume_run`, `replay_run`, `cancel_run`, `recover_runs`, node checkpoints and ordered events. `ToolPlugin` + `ToolGovernor` enforce `ToolContext` tenant/user/run/node propagation, permissions, approval, timeouts, idempotent replay, outbox emission and compensation. A complete runnable SDK-only example lives in [`examples/enterprise_closed_loop`](examples/enterprise_closed_loop).

#### DSL Task Executor Fields (Tool / SQL)

Workflow definitions can be YAML, TOML or JSON; tool and SQL tasks use:

```yaml
nodes:
  - type: task
    id: charge
    executor_type: tool
    tool_name: billing.charge         # alias: tool
    arguments: { amount: "{{ input.amount }}" }
    permissions: ["billing:write"]    # ToolContext permissions; supports "*" and "prefix:*"
    approval: approved                # alias: approval_status (approved|rejected|pending|not_required)
    timeout_ms: 5000                  # must be > 0
    outbox_topic: billing.events      # enqueues an outbox entry on success

  - type: task
    id: load
    executor_type: sql
    data_source_id: "<data-source-uuid>"
    query: "SELECT label, amount FROM orders WHERE label = $1"
    params: ["{{ run.input.label }}"] # template-rendered positional ($1, $2, ...) params
    mode: read                        # read (default) | write
    max_rows: 50
    timeout_ms: 5000
```

Task nodes also support `executor_type: function | http | script`, node `config.on_error` failure/compensation routing and `retry_policy`; workflows support `task`, `llm_agent`, `wait` (HITL pause/resume), `loop`, `parallel`/`join`, `sub_workflow` and `transform` nodes.

The runtime mode is most suitable for scenarios that require building complete agent workflows, specifically including:

  ---
1. Multi-agent collaboration scenarios

The runtime provides a message bus (SimpleMessageBus) and agent registration system, supporting communication between agents:
- Point-to-point communication (send_to_agent)
- Broadcast messages (broadcast)
- Topic pub/sub (publish_to_topic/subscribe_topic)
- Role management (get_agents_by_role)

When you need multiple agents to collaborate on complex tasks (such as master-slave architecture, division of labor), the runtime's communication mechanism can significantly simplify development.

  ---
2. Event-driven agent applications

The runtime has a built-in event loop (run_with_receiver/run_event_loop) and interrupt handling system, automatically managing:
- Event reception and dispatch
- Agent state lifecycle
- Timeout and interrupt handling

Suitable for building applications that need to respond to external events or timers (such as real-time dialogue systems, event response robots).

  ---
3. Structured agent building

The runtime provides AgentBuilder fluent API, simplifying agent:
- Configuration management
- Plugin integration
- Capability declaration
- Port configuration

Suitable for scenarios where you need to quickly build standardized agents, especially when you need to uniformly manage multiple agent configurations.

  ---
4. Production-grade applications

The runtime provides comprehensive:
- Health checks and state management
- Logging and monitoring integration
- Error handling mechanisms

Suitable for building production applications that need stable operation, rather than simple plugin testing or prototype development.

## CLI Production Smoke Example

To verify CLI production readiness from a user perspective, MoFA includes a
black-box smoke example:

- Path: `examples/cli_production_smoke`
- Runner: invokes the built `mofa` binary in isolated `XDG_*` directories
- Validation: exit codes + stable output tokens (no brittle full snapshots)

Coverage in this smoke run:

- Top-level commands: `info`, `config path`, `config list`
- Agent commands: `start`, `status`, `list`, `restart`, `stop`
- Session commands: `list`, `show`, `export`, `delete`
- Plugin commands: `list`, `info`, `uninstall`
- Tool commands: `list`, `info`

Run it:

```bash
# repo root
cargo build -p mofa-cli

# examples workspace
cd examples
cargo run -p cli_production_smoke
cargo test -p cli_production_smoke
```

Optional binary override:

```bash
export MOFA_BIN=/absolute/path/to/mofa
```

Limitations:

- This smoke flow is manually run (not CI-gated in this PR).
- Assertions focus on behavior and persistence effects, not exact formatting.

## Documentation

- [API Documentation](https://docs.rs/mofa-sdk)
- [Security Guide](docs/security.md) - Comprehensive security documentation
- [GitHub Repository](https://github.com/mofa-org/mofa)
- [Examples](examples/)

## Security

MoFA is designed with security-first principles. Key security features include:

- **WASM Sandboxing**: Strong isolation for compile-time plugins
- **Rhai Script Limits**: Configurable resource limits for runtime scripts (memory, CPU, operations)
- **Type Safety**: Rust's memory safety and type system prevent entire classes of vulnerabilities
- **Credential Management**: Environment variable support for secure credential handling
- **Plugin Verification**: Version tracking and integrity checks for plugins

For comprehensive security documentation, including:
- Credential management best practices
- Runtime scripting security configuration
- Plugin security guidelines
- Production deployment security checklist
- Threat model and attack surface analysis

Please see our [Security Guide](docs/security.md) and [Security Policy](SECURITY.md).

**Reporting Vulnerabilities**: If you discover a security vulnerability, please report it privately through our [Security Policy](SECURITY.md).

## Contributing

We welcome contributions! Please check out our [contributing guide](CONTRIBUTING.md) for more details.

We ❤️ first-time contributors! Check out our [`good-first-issue`](https://github.com/mofa-org/mofa/issues?q=is%3Aissue+is%3Aopen+label%3A%22good+first+issue%22) labels to get started.

## 🌐 Ecosystem & Related Repos

| Repository | Description | Status |
|---|---|---|
| [mofa-studio](https://github.com/mofa-org/mofa-studio) | GPU-accelerated desktop voice-chat & model management app (Makepad) | 🚧 Prototype |
| [GSoC](https://github.com/mofa-org/GSoC) | Google Summer of Code 2026 ideas & proposal guide | ✅ Active |
| [mofa-input](https://github.com/mofa-org/mofa-input) | High-performance local AI voice input | ✅ Active |
| [mofa-local-llm](https://github.com/mofa-org/mofa-local-llm) | Local LLM inference with OpenAI-compatible API (integrates with mofa-gateway) | ✅ Active |
| [makepad-chart](https://github.com/mofa-org/makepad-chart) | GPU-accelerated chart widgets for Makepad | ✅ Active |
| [makepad-flow](https://github.com/mofa-org/makepad-flow) | Flow chart widget for visual workflow editing | ✅ Active |
| [makepad-d3](https://github.com/mofa-org/makepad-d3) | D3-style data visualization for Makepad | ✅ Active |

## 🎓 GSoC 2026

MoFA is participating in **Google Summer of Code 2026** as a first-time organization! We have **6 exciting project ideas** covering plugin systems, observability dashboards, edge orchestrators, time-travel debuggers, and more.

👉 **[Check out our GSoC Ideas List](https://github.com/mofa-org/GSoC/blob/main/ideas-list.md)**

## Community

- GitHub Discussions: [https://github.com/mofa-org/mofa/discussions](https://github.com/mofa-org/mofa/discussions)
- Discord: [https://discord.com/invite/hKJZzDMMm9](https://discord.com/invite/hKJZzDMMm9)

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=mofa-org/mofa&type=Date)](https://www.star-history.com/#mofa-org/mofa&Date)

## 🙏 Acknowledgments

MoFA stands on the shoulders of giants:

- [Rust](https://www.rust-lang.org/) - Perfect combination of performance and safety
- [UniFFI](https://mozilla.github.io/uniffi-rs/) - Mozilla's multi-language binding magic
- [Rhai](https://rhai.rs/) - Powerful embedded scripting engine
- [Tokio](https://tokio.rs/) - Async runtime cornerstone
- [Ractor](https://github.com/slawlor/ractor) - Actor model concurrency framework
- [Wasmtime](https://wasmtime.dev/) - WebAssembly runtime

## Support

源起之道支持｜Supported by Upstream Labs

## License

[Apache License 2.0](./LICENSE)
