//! Durable workflow runtime: definitions, execution engine, waits, recovery and events.
//!
//! The engine interprets [`WorkflowDefinition`] graphs, persists node runs and
//! checkpoints after every transition, and exposes a small service surface that
//! the gateway wraps with HTTP endpoints.

use crate::workflow::dsl::{
    AgentRef, ConditionDef, EdgeDefinition, LoopConditionDef, NodeConfigDef, NodeDefinition,
    RetryPolicy as DslRetryPolicy, SqlTaskMode, TaskExecutorDef, TransformDef, WorkflowDefinition,
};
use async_trait::async_trait;
use chrono::Utc;
use futures::stream::{FuturesUnordered, StreamExt};
use mofa_kernel::agent::components::governance::{ToolApprovalStatus, ToolContext};
use mofa_kernel::data::{SqlExecutor, SqlMode, SqlRequest, SqlStatement};
use mofa_kernel::workflow::{
    NodeRunStatus, WorkflowCheckpoint, WorkflowDefinitionRecord, WorkflowEvent, WorkflowNodeRun,
    WorkflowRun, WorkflowRunStatus, WorkflowRuntimeError, WorkflowRuntimeResult,
    WorkflowRuntimeStore, WorkflowVersionInfo,
};
use mofa_plugins::{ToolCall, ToolGovernor, ToolPlugin};
use parking_lot::RwLock as SyncRwLock;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

const MAX_STEPS: usize = 100_000;
const DEFAULT_NODE_TIMEOUT_MS: u64 = 60_000;

/// Result alias used by runtime callers.
pub type RuntimeResult<T> = WorkflowRuntimeResult<T>;

// ─────────────────────────────────────────────────────────────────────────────
// Extension points
// ─────────────────────────────────────────────────────────────────────────────

/// Context passed to registered function task handlers.
#[derive(Debug, Clone)]
pub struct TaskCallContext {
    /// Calling tenant.
    pub tenant_id: Uuid,
    /// Calling user, if present.
    pub user_id: Option<Uuid>,
    /// Parent run ID.
    pub run_id: Uuid,
    /// Workflow definition ID.
    pub workflow_id: String,
    /// Current node ID.
    pub node_id: String,
    /// Rendered node input.
    pub input: Value,
    /// Workflow variables.
    pub variables: HashMap<String, Value>,
    /// Stable idempotency key for the node execution.
    pub idempotency_key: String,
    /// Attempt number (1-based).
    pub attempt: u32,
}

/// Future returned by a function task handler.
pub type TaskHandlerFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send + 'static>>;

/// Function task handler.
pub type TaskHandler = Arc<dyn Fn(TaskCallContext) -> TaskHandlerFuture + Send + Sync + 'static>;

/// Context passed to registered LLM agent handlers.
#[derive(Debug, Clone)]
pub struct WorkflowAgentContext {
    /// Agent ID referenced by the node.
    pub agent_id: String,
    /// Optional prompt template.
    pub prompt_template: Option<String>,
    /// Rendered node input.
    pub input: Value,
    /// Workflow variables.
    pub variables: HashMap<String, Value>,
    /// Calling tenant.
    pub tenant_id: Uuid,
    /// Calling user.
    pub user_id: Option<Uuid>,
    /// Parent run ID.
    pub run_id: Uuid,
    /// Node ID.
    pub node_id: String,
}

/// Agent invocation contract used by `llm_agent` nodes.
#[async_trait]
pub trait WorkflowAgent: Send + Sync {
    /// Invoke the agent and return a JSON output value.
    async fn invoke(&self, ctx: WorkflowAgentContext) -> Result<Value, String>;
}

/// Adapter that exposes an existing foundation `LLMAgent` to workflow nodes.
pub struct LlmAgentWorkflowAgent {
    agent: Arc<crate::llm::LLMAgent>,
    #[cfg(feature = "enterprise")]
    billing_services: SyncRwLock<Option<Arc<crate::enterprise::EnterpriseServices>>>,
}

impl LlmAgentWorkflowAgent {
    /// Wrap an `LLMAgent`.
    pub fn new(agent: Arc<crate::llm::LLMAgent>) -> Self {
        Self {
            agent,
            #[cfg(feature = "enterprise")]
            billing_services: SyncRwLock::new(None),
        }
    }

    /// Attach enterprise billing services used to meter node invocations.
    ///
    /// When omitted, the adapter reuses the billing services configured on the
    /// wrapped [`crate::llm::LLMAgent`] (if any).
    #[cfg(feature = "enterprise")]
    pub fn with_billing_services(
        mut self,
        services: Arc<crate::enterprise::EnterpriseServices>,
    ) -> Self {
        self.billing_services = SyncRwLock::new(Some(services));
        self
    }

    /// Replace or clear the enterprise billing services used by this adapter.
    #[cfg(feature = "enterprise")]
    pub fn set_billing_services(
        &self,
        services: Option<Arc<crate::enterprise::EnterpriseServices>>,
    ) {
        *self.billing_services.write() = services;
    }
}

#[async_trait]
impl WorkflowAgent for LlmAgentWorkflowAgent {
    async fn invoke(&self, ctx: WorkflowAgentContext) -> Result<Value, String> {
        let input_text = match &ctx.input {
            Value::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        let prompt = match ctx.prompt_template {
            Some(template) => template
                .replace("{{ input }}", &input_text)
                .replace("{{input}}", &input_text)
                .replace("{{ input | json }}", &input_text),
            None => input_text,
        };

        #[cfg(feature = "enterprise")]
        {
            let services = self
                .billing_services
                .read()
                .clone()
                .or_else(|| self.agent.enterprise_billing().map(|b| b.services.clone()));
            if let Some(services) = services {
                let mut billing = crate::enterprise::EnterpriseBillingConfig::new(
                    services,
                    ctx.tenant_id,
                    ctx.user_id,
                );
                if let Some(configured) = self.agent.enterprise_billing() {
                    billing.agent_id = configured.agent_id.clone();
                    billing.session_id = configured.session_id.clone();
                }
                if billing.agent_id.is_none() {
                    billing.agent_id = Some(ctx.agent_id.clone());
                }
                if billing.session_id.is_none() {
                    billing.session_id = Some(format!("workflow:{}", ctx.run_id));
                }
                return self
                    .agent
                    .chat_with_billing_scope(prompt, billing)
                    .await
                    .map(Value::String)
                    .map_err(|e| e.to_string());
            }
        }

        let _ = (&ctx.agent_id, ctx.run_id, ctx.node_id, &ctx.variables);
        self.agent
            .chat(&prompt)
            .await
            .map(Value::String)
            .map_err(|e| e.to_string())
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Service options and results
// ─────────────────────────────────────────────────────────────────────────────

/// Options for starting a workflow run.
#[derive(Debug, Clone)]
pub struct StartRunOptions {
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Workflow ID from metadata.
    pub workflow_id: String,
    /// Optional definition version; latest when omitted.
    pub version: Option<String>,
    /// Run input JSON.
    pub input: Value,
    /// Optional tenant-scoped idempotency key.
    pub idempotency_key: Option<String>,
    /// Authenticated user that started the run.
    pub created_by: Option<Uuid>,
    /// Execute synchronously until terminal/paused when true; spawn when false.
    pub wait: bool,
}

/// Result of starting (or replaying) a workflow run.
#[derive(Debug, Clone)]
pub struct StartRunResult {
    /// Created or existing run.
    pub run: WorkflowRun,
    /// Whether an idempotency key replayed an existing run.
    pub replayed: bool,
}

/// Options for resuming a paused run.
#[derive(Debug, Clone)]
pub struct ResumeRunOptions {
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Run ID.
    pub run_id: Uuid,
    /// Expected waiting node ID, when the caller wants optimistic checking.
    pub node_id: Option<String>,
    /// External input delivered to the waiting node.
    pub input: Value,
}

/// Options for replaying a completed, failed or cancelled run.
#[derive(Debug, Clone)]
pub struct ReplayRunOptions {
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Source run to replay.
    pub run_id: Uuid,
    /// Definition version to use; the source run's version when omitted.
    pub version: Option<String>,
    /// Optional tenant-scoped idempotency key for the new run.
    pub idempotency_key: Option<String>,
    /// Authenticated user starting the replay.
    pub created_by: Option<Uuid>,
    /// Execute synchronously until terminal/paused when true.
    pub wait: bool,
}

/// Result of replaying a run.
#[derive(Debug, Clone)]
pub struct ReplayRunResult {
    /// Source run ID.
    pub source_run_id: Uuid,
    /// Newly created (or idempotently replayed) run.
    pub run: WorkflowRun,
    /// Whether the caller's idempotency key matched an existing run.
    pub replayed: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// Durable runtime
// ─────────────────────────────────────────────────────────────────────────────

/// High-level durable workflow service backed by a [`WorkflowRuntimeStore`].
#[derive(Clone)]
pub struct WorkflowRuntime {
    store: Arc<dyn WorkflowRuntimeStore>,
    engine: Arc<WorkflowExecutionEngine>,
}

impl WorkflowRuntime {
    /// Create a runtime with a durable store and default engine settings.
    pub fn new(store: Arc<dyn WorkflowRuntimeStore>) -> Self {
        let engine = Arc::new(WorkflowExecutionEngine::new(store.clone()));
        Self { store, engine }
    }

    /// Create a runtime from a pre-configured execution engine.
    pub fn from_engine(engine: Arc<WorkflowExecutionEngine>) -> Self {
        Self {
            store: engine.store().clone(),
            engine,
        }
    }

    /// Access the execution engine for handler/SQL registration.
    pub fn engine(&self) -> &Arc<WorkflowExecutionEngine> {
        &self.engine
    }

    /// Shared runtime store.
    pub fn store(&self) -> Arc<dyn WorkflowRuntimeStore> {
        self.store.clone()
    }

    /// Validate and save a versioned workflow definition.
    pub async fn save_definition(
        &self,
        tenant_id: Uuid,
        definition: &WorkflowDefinition,
    ) -> RuntimeResult<WorkflowDefinitionRecord> {
        validate_definition(definition)?;
        let now = Utc::now();
        let version = definition_version(definition);
        let record = WorkflowDefinitionRecord {
            tenant_id,
            workflow_id: definition.metadata.id.clone(),
            version,
            name: definition.metadata.name.clone(),
            description: definition.metadata.description.clone(),
            definition: serde_json::to_value(definition)
                .map_err(|e| WorkflowRuntimeError::InvalidInput(e.to_string()))?,
            created_at: now,
            updated_at: now,
        };
        self.store.save_definition(&record).await?;
        // Saving a version publishes it by default. Callers that want to pin
        // an older version can explicitly activate it afterwards.
        match self
            .store
            .set_active_definition(tenant_id, &record.workflow_id, &record.version)
            .await
        {
            Ok(()) | Err(WorkflowRuntimeError::Unsupported(_)) => {}
            Err(err) => return Err(err),
        }
        Ok(record)
    }

    /// Fetch a specific definition version or the active/latest one.
    pub async fn get_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
        version: Option<&str>,
    ) -> RuntimeResult<WorkflowDefinitionRecord> {
        let record = match version {
            Some(version) => {
                self.store
                    .get_definition(tenant_id, workflow_id, version)
                    .await?
            }
            None => {
                self.store
                    .get_active_definition(tenant_id, workflow_id)
                    .await?
            }
        };
        record.ok_or_else(|| {
            WorkflowRuntimeError::NotFound(format!(
                "workflow {workflow_id} version {}",
                version.unwrap_or("active")
            ))
        })
    }

    /// List all stored workflow definition versions for a tenant.
    pub async fn list_definitions(
        &self,
        tenant_id: Uuid,
    ) -> RuntimeResult<Vec<WorkflowDefinitionRecord>> {
        self.store.list_definitions(tenant_id).await
    }

    /// List every stored version of one workflow with activation markers.
    pub async fn list_versions(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> RuntimeResult<Vec<WorkflowVersionInfo>> {
        let active = self
            .store
            .get_active_definition(tenant_id, workflow_id)
            .await?
            .map(|record| record.version);
        let versions = self
            .store
            .list_definition_versions(tenant_id, workflow_id)
            .await?;
        if versions.is_empty() {
            return Err(WorkflowRuntimeError::NotFound(format!(
                "workflow {workflow_id}"
            )));
        }
        Ok(versions
            .iter()
            .map(|record| {
                WorkflowVersionInfo::from_record(
                    record,
                    active.as_deref() == Some(record.version.as_str()),
                )
            })
            .collect())
    }

    /// Activate a stored version for future runs and return its summary.
    pub async fn activate_version(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
        version: &str,
    ) -> RuntimeResult<WorkflowVersionInfo> {
        let record = self
            .store
            .get_definition(tenant_id, workflow_id, version)
            .await?
            .ok_or_else(|| {
                WorkflowRuntimeError::NotFound(format!("workflow {workflow_id} version {version}"))
            })?;
        self.store
            .set_active_definition(tenant_id, workflow_id, version)
            .await?;
        Ok(WorkflowVersionInfo::from_record(&record, true))
    }

    /// Start a workflow run (synchronously by default; async spawn when `wait == false`).
    pub async fn start_run(&self, options: StartRunOptions) -> RuntimeResult<StartRunResult> {
        let key = options
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string);
        if let Some(key) = key.as_deref()
            && let Some(existing) = self
                .store
                .find_run_by_idempotency(options.tenant_id, key)
                .await?
        {
            return replay_or_conflict(existing, &options, key);
        }

        let record = self
            .get_definition(
                options.tenant_id,
                &options.workflow_id,
                options.version.as_deref(),
            )
            .await?;
        let definition: WorkflowDefinition = serde_json::from_value(record.definition.clone())
            .map_err(|e| {
                WorkflowRuntimeError::Storage(format!("invalid stored definition: {e}"))
            })?;
        validate_definition(&definition)?;
        validate_input_schema(
            definition.config.input_schema.as_ref(),
            &options.input,
            "workflow input",
        )?;

        let now = Utc::now();
        let run = WorkflowRun {
            id: Uuid::now_v7(),
            tenant_id: options.tenant_id,
            workflow_id: options.workflow_id.clone(),
            workflow_version: record.version,
            status: WorkflowRunStatus::Pending,
            input: options.input.clone(),
            output: None,
            current_node_id: None,
            error: None,
            idempotency_key: key.clone(),
            created_by: options.created_by,
            created_at: now,
            started_at: None,
            completed_at: None,
            updated_at: now,
        };
        let run = match self.store.create_run(&run).await {
            Ok(run) => run,
            Err(WorkflowRuntimeError::Conflict(_)) if key.is_some() => {
                if let Some(existing) = self
                    .store
                    .find_run_by_idempotency(options.tenant_id, key.as_deref().unwrap())
                    .await?
                {
                    return replay_or_conflict(existing, &options, key.as_deref().unwrap());
                }
                return Err(WorkflowRuntimeError::Conflict(
                    "idempotency key conflict".to_string(),
                ));
            }
            Err(err) => return Err(err),
        };

        self.engine
            .emit_event(
                &run.id,
                "run_created",
                None,
                json!({ "workflow_id": run.workflow_id, "version": run.workflow_version }),
            )
            .await?;

        if options.wait {
            let finished = self.engine.clone().execute_run(run.id).await?;
            Ok(StartRunResult {
                run: finished,
                replayed: false,
            })
        } else {
            let engine = self.engine.clone();
            let run_id = run.id;
            tokio::spawn(async move {
                if let Err(err) = engine.execute_run(run_id).await {
                    warn!(%run_id, %err, "background workflow execution failed");
                }
            });
            Ok(StartRunResult {
                run,
                replayed: false,
            })
        }
    }

    /// Replay a terminal run with its original input.
    ///
    /// The source run's definition version is used unless `options.version`
    /// overrides it. Replays are normal runs: they get their own ID, node
    /// runs, checkpoints and events. An explicit idempotency key makes replay
    /// itself idempotent; without one a unique key derived from the source run
    /// is generated so duplicate HTTP retries never execute twice.
    pub async fn replay_run(&self, options: ReplayRunOptions) -> RuntimeResult<ReplayRunResult> {
        let source = self.get_run(options.tenant_id, options.run_id).await?;
        let idempotency_key = options
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("replay:{}:{}", source.id, Uuid::now_v7()));
        let started = self
            .start_run(StartRunOptions {
                tenant_id: options.tenant_id,
                workflow_id: source.workflow_id.clone(),
                version: options
                    .version
                    .or_else(|| Some(source.workflow_version.clone())),
                input: source.input.clone(),
                idempotency_key: Some(idempotency_key),
                created_by: options.created_by,
                wait: options.wait,
            })
            .await?;
        if !started.replayed {
            self.engine
                .emit_event(
                    &source.id,
                    "run_replayed",
                    None,
                    json!({
                        "new_run_id": started.run.id,
                        "new_run_version": started.run.workflow_version,
                    }),
                )
                .await?;
        }
        Ok(ReplayRunResult {
            source_run_id: source.id,
            run: started.run,
            replayed: started.replayed,
        })
    }

    /// Fetch a tenant-scoped run.
    pub async fn get_run(&self, tenant_id: Uuid, run_id: Uuid) -> RuntimeResult<WorkflowRun> {
        self.store
            .get_run(tenant_id, run_id)
            .await?
            .ok_or_else(|| WorkflowRuntimeError::NotFound(format!("workflow run {run_id}")))
    }

    /// List tenant runs.
    pub async fn list_runs(
        &self,
        tenant_id: Uuid,
        workflow_id: Option<&str>,
        status: Option<WorkflowRunStatus>,
        limit: i64,
    ) -> RuntimeResult<Vec<WorkflowRun>> {
        self.store
            .list_runs(tenant_id, workflow_id, status, limit)
            .await
    }

    /// List node runs of a tenant-scoped run.
    pub async fn list_node_runs(
        &self,
        tenant_id: Uuid,
        run_id: Uuid,
    ) -> RuntimeResult<Vec<WorkflowNodeRun>> {
        self.get_run(tenant_id, run_id).await?;
        self.store.list_node_runs(run_id).await
    }

    /// Fetch the latest checkpoint of a tenant-scoped run.
    pub async fn get_checkpoint(
        &self,
        tenant_id: Uuid,
        run_id: Uuid,
    ) -> RuntimeResult<Option<WorkflowCheckpoint>> {
        self.get_run(tenant_id, run_id).await?;
        self.store.get_checkpoint(run_id).await
    }

    /// List events for a tenant-scoped run after a cursor.
    pub async fn list_events(
        &self,
        tenant_id: Uuid,
        run_id: Uuid,
        after_seq: i64,
        limit: i64,
    ) -> RuntimeResult<Vec<WorkflowEvent>> {
        self.get_run(tenant_id, run_id).await?;
        self.store.list_events(run_id, after_seq, limit).await
    }

    /// Cancel a non-terminal run.
    pub async fn cancel_run(&self, tenant_id: Uuid, run_id: Uuid) -> RuntimeResult<WorkflowRun> {
        let mut run = self.get_run(tenant_id, run_id).await?;
        if run.status == WorkflowRunStatus::Cancelled {
            return Ok(run);
        }
        if run.status.is_terminal() {
            return Err(WorkflowRuntimeError::Conflict(format!(
                "run {run_id} is already {}",
                run.status.as_str()
            )));
        }
        let now = Utc::now();
        for mut node in self.store.list_node_runs(run_id).await? {
            if matches!(node.status, NodeRunStatus::Running | NodeRunStatus::Waiting) {
                node.status = NodeRunStatus::Cancelled;
                node.error = Some("run cancelled".to_string());
                node.completed_at = Some(now);
                node.updated_at = now;
                self.store.upsert_node_run(&node).await?;
            }
        }
        run.status = WorkflowRunStatus::Cancelled;
        run.current_node_id = None;
        run.completed_at = Some(now);
        run.updated_at = now;
        self.store.update_run(&run).await?;
        self.engine
            .emit_event(&run_id, "run_cancelled", None, json!({}))
            .await?;
        Ok(run)
    }

    /// Resume a paused run, delivering `input` to the waiting node.
    pub async fn resume_run(&self, options: ResumeRunOptions) -> RuntimeResult<WorkflowRun> {
        let run = self.get_run(options.tenant_id, options.run_id).await?;
        if run.status != WorkflowRunStatus::Paused {
            return Err(WorkflowRuntimeError::Conflict(format!(
                "run {} is not paused (status {})",
                run.id,
                run.status.as_str()
            )));
        }
        let mut checkpoint =
            self.store.get_checkpoint(run.id).await?.ok_or_else(|| {
                WorkflowRuntimeError::Conflict("run has no checkpoint".to_string())
            })?;
        let waiting_node = checkpoint
            .waiting_node_id
            .clone()
            .ok_or_else(|| WorkflowRuntimeError::Conflict("run has no waiting node".to_string()))?;
        if let Some(expected) = options.node_id.as_deref()
            && expected != waiting_node
        {
            return Err(WorkflowRuntimeError::InvalidInput(format!(
                "run is waiting at node '{waiting_node}', not '{expected}'"
            )));
        }
        let record = self
            .get_definition(run.tenant_id, &run.workflow_id, Some(&run.workflow_version))
            .await?;
        let definition: WorkflowDefinition =
            serde_json::from_value(record.definition).map_err(|e| {
                WorkflowRuntimeError::Storage(format!("invalid stored definition: {e}"))
            })?;
        if let Some(node) = definition
            .nodes
            .iter()
            .find(|n| n.id() == waiting_node.as_str())
        {
            validate_input_schema(
                node_config(node).output_schema.as_ref(),
                &options.input,
                "resume input",
            )?;
        }

        let mut node = self
            .store
            .get_node_run(run.id, &waiting_node)
            .await?
            .ok_or_else(|| {
                WorkflowRuntimeError::Storage(format!("waiting node run {waiting_node} missing"))
            })?;
        if node.status == NodeRunStatus::Completed {
            return Err(WorkflowRuntimeError::Conflict(format!(
                "waiting node {waiting_node} was already resumed"
            )));
        }
        let now = Utc::now();
        node.status = NodeRunStatus::Completed;
        node.output = Some(options.input.clone());
        node.error = None;
        node.completed_at = Some(now);
        node.updated_at = now;
        self.store.upsert_node_run(&node).await?;

        let mut state = decode_state(&checkpoint.state);
        state
            .completed
            .insert(waiting_node.clone(), options.input.clone());
        state.processed.insert(waiting_node.clone());
        state.steps.push(waiting_node.clone());
        state
            .variables
            .insert("last_output".to_string(), options.input.clone());
        checkpoint.state = encode_state(&state)?;
        checkpoint.waiting_node_id = None;
        checkpoint.next_node_id = None;
        checkpoint.updated_at = now;
        self.store.save_checkpoint(&checkpoint).await?;

        let mut resumed = run;
        resumed.status = WorkflowRunStatus::Running;
        resumed.current_node_id = None;
        resumed.error = None;
        resumed.updated_at = now;
        self.store.update_run(&resumed).await?;
        self.engine
            .emit_event(
                &resumed.id,
                "run_resumed",
                Some(&waiting_node),
                json!({ "input": options.input }),
            )
            .await?;
        self.engine.clone().execute_run(resumed.id).await
    }

    /// Resume every pending/running run after a process restart.
    pub async fn recover_runs(&self) -> RuntimeResult<Vec<Uuid>> {
        let runs = self.store.list_recoverable_runs(1000).await?;
        let mut recovered = Vec::with_capacity(runs.len());
        for run in runs {
            let run_id = run.id;
            match self.engine.clone().execute_run(run_id).await {
                Ok(_) => recovered.push(run_id),
                Err(err) => {
                    warn!(%run_id, %err, "failed to recover workflow run");
                }
            }
        }
        Ok(recovered)
    }
}

fn replay_or_conflict(
    existing: WorkflowRun,
    options: &StartRunOptions,
    key: &str,
) -> RuntimeResult<StartRunResult> {
    if existing.workflow_id != options.workflow_id || existing.input != options.input {
        return Err(WorkflowRuntimeError::Conflict(format!(
            "idempotency key '{key}' was already used with a different workflow or input"
        )));
    }
    Ok(StartRunResult {
        run: existing,
        replayed: true,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Engine
// ─────────────────────────────────────────────────────────────────────────────

/// Executes persisted workflow definitions with durable checkpoints and events.
pub struct WorkflowExecutionEngine {
    store: Arc<dyn WorkflowRuntimeStore>,
    http: reqwest::Client,
    functions: RwLock<HashMap<String, TaskHandler>>,
    agents: RwLock<HashMap<String, Arc<dyn WorkflowAgent>>>,
    sql: SyncRwLock<Option<Arc<dyn SqlExecutor>>>,
    tool_plugin: SyncRwLock<Option<Arc<ToolPlugin>>>,
    governor: SyncRwLock<Option<Arc<ToolGovernor>>>,
    #[cfg(feature = "enterprise")]
    enterprise_services: SyncRwLock<Option<Arc<crate::enterprise::EnterpriseServices>>>,
}

impl WorkflowExecutionEngine {
    /// Create an engine bound to a durable store.
    pub fn new(store: Arc<dyn WorkflowRuntimeStore>) -> Self {
        Self {
            store,
            http: reqwest::Client::builder()
                .user_agent("mofa-workflow-runtime/0.1")
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            functions: RwLock::new(HashMap::new()),
            agents: RwLock::new(HashMap::new()),
            sql: SyncRwLock::new(None),
            tool_plugin: SyncRwLock::new(None),
            governor: SyncRwLock::new(None),
            #[cfg(feature = "enterprise")]
            enterprise_services: SyncRwLock::new(None),
        }
    }

    /// Borrow the backing store.
    pub fn store(&self) -> &Arc<dyn WorkflowRuntimeStore> {
        &self.store
    }

    /// Register a function task handler.
    pub async fn register_function(&self, name: impl Into<String>, handler: TaskHandler) {
        self.functions.write().await.insert(name.into(), handler);
    }

    /// Register a workflow agent adapter.
    pub async fn register_agent(&self, name: impl Into<String>, agent: Arc<dyn WorkflowAgent>) {
        self.agents.write().await.insert(name.into(), agent);
    }

    /// Register an LLM agent under an agent ID.
    pub async fn register_llm_agent(
        &self,
        name: impl Into<String>,
        agent: Arc<crate::llm::LLMAgent>,
    ) {
        #[cfg(feature = "enterprise")]
        let adapter: Arc<dyn WorkflowAgent> = {
            let mut adapter = LlmAgentWorkflowAgent::new(agent);
            if let Some(services) = self.enterprise_services.read().clone() {
                adapter = adapter.with_billing_services(services);
            }
            Arc::new(adapter)
        };
        #[cfg(not(feature = "enterprise"))]
        let adapter: Arc<dyn WorkflowAgent> = Arc::new(LlmAgentWorkflowAgent::new(agent));
        self.register_agent(name, adapter).await;
    }

    /// Attach a SQL executor for `sql` tasks.
    pub async fn set_sql_executor(&self, executor: Arc<dyn SqlExecutor>) {
        self.set_sql_executor_sync(executor);
    }

    /// Synchronously attach a SQL executor (used by embedders that wire
    /// services while building a router).
    pub fn set_sql_executor_sync(&self, executor: Arc<dyn SqlExecutor>) {
        *self.sql.write() = Some(executor);
    }

    /// Attach a governed tool plugin for `tool` tasks.
    pub async fn set_tool_plugin(&self, plugin: impl Into<Arc<ToolPlugin>>) {
        self.set_tool_plugin_sync(plugin);
    }

    /// Synchronously attach a governed tool plugin for `tool` tasks.
    pub fn set_tool_plugin_sync(&self, plugin: impl Into<Arc<ToolPlugin>>) {
        *self.tool_plugin.write() = Some(plugin.into());
    }

    /// Attach a tool governor used when executing `tool` tasks.
    ///
    /// The governor overrides any governor already attached to the injected
    /// tool plugin while sharing its stores.
    pub async fn set_governor(&self, governor: Arc<ToolGovernor>) {
        self.set_governor_sync(governor);
    }

    /// Synchronously attach a tool governor used when executing `tool` tasks.
    pub fn set_governor_sync(&self, governor: Arc<ToolGovernor>) {
        *self.governor.write() = Some(governor);
    }

    /// Attach enterprise billing services used to meter `llm_agent` nodes.
    #[cfg(feature = "enterprise")]
    pub async fn set_enterprise_services(
        &self,
        services: Arc<crate::enterprise::EnterpriseServices>,
    ) {
        self.set_enterprise_services_sync(services);
    }

    /// Synchronously attach enterprise billing services for `llm_agent` nodes.
    #[cfg(feature = "enterprise")]
    pub fn set_enterprise_services_sync(
        &self,
        services: Arc<crate::enterprise::EnterpriseServices>,
    ) {
        *self.enterprise_services.write() = Some(services);
    }

    async fn emit_event(
        &self,
        run_id: &Uuid,
        event_type: &str,
        node_id: Option<&str>,
        payload: Value,
    ) -> RuntimeResult<WorkflowEvent> {
        self.store
            .append_event(&WorkflowEvent {
                id: Uuid::nil(),
                run_id: *run_id,
                seq: 0,
                event_type: event_type.to_string(),
                node_id: node_id.map(str::to_string),
                payload,
                created_at: Utc::now(),
            })
            .await
    }

    async fn refresh_run(&self, run_id: Uuid) -> RuntimeResult<WorkflowRun> {
        self.store
            .get_run_unscoped(run_id)
            .await?
            .ok_or_else(|| WorkflowRuntimeError::NotFound(format!("workflow run {run_id}")))
    }

    async fn save_checkpoint(
        &self,
        run_id: Uuid,
        state: &RunState,
        next_node_id: Option<String>,
        waiting_node_id: Option<String>,
    ) -> RuntimeResult<()> {
        self.store
            .save_checkpoint(&WorkflowCheckpoint {
                run_id,
                state: serde_json::to_value(state)
                    .map_err(|e| WorkflowRuntimeError::Storage(e.to_string()))?,
                next_node_id,
                waiting_node_id,
                updated_at: Utc::now(),
            })
            .await
    }

    fn run_boxed(
        self: Arc<Self>,
        run_id: Uuid,
    ) -> Pin<Box<dyn Future<Output = RuntimeResult<WorkflowRun>> + Send>> {
        Box::pin(async move { self.execute_run(run_id).await })
    }

    /// Execute (or resume) a persisted run until it completes, fails, pauses or
    /// is cancelled. Safe to call again after a crash.
    pub async fn execute_run(self: Arc<Self>, run_id: Uuid) -> RuntimeResult<WorkflowRun> {
        let mut run = self.refresh_run(run_id).await?;
        if run.status.is_terminal() || run.status == WorkflowRunStatus::Paused {
            return Ok(run);
        }
        let record = self
            .store
            .get_definition(run.tenant_id, &run.workflow_id, &run.workflow_version)
            .await?
            .or(self
                .store
                .latest_definition(run.tenant_id, &run.workflow_id)
                .await?);
        let record = record.ok_or_else(|| {
            WorkflowRuntimeError::NotFound(format!(
                "workflow {} version {}",
                run.workflow_id, run.workflow_version
            ))
        })?;
        let definition: WorkflowDefinition =
            serde_json::from_value(record.definition).map_err(|e| {
                WorkflowRuntimeError::Storage(format!("invalid stored definition: {e}"))
            })?;
        validate_definition(&definition)?;

        let had_checkpoint = self.store.get_checkpoint(run_id).await?.is_some();
        let mut state = match self.store.get_checkpoint(run_id).await? {
            Some(cp) => decode_state(&cp.state),
            None => RunState::default(),
        };
        // Hydrate state from persisted node runs so a crash between persisting a
        // node run and saving its checkpoint does not re-execute completed nodes.
        self.hydrate_state(run_id, &definition, &mut state).await?;

        let resuming = had_checkpoint || run.started_at.is_some() || !state.steps.is_empty();
        let now = Utc::now();
        if run.started_at.is_none() {
            run.started_at = Some(now);
        }
        run.status = WorkflowRunStatus::Running;
        run.error = None;
        run.current_node_id = None;
        run.updated_at = now;
        self.store.update_run(&run).await?;
        self.emit_event(
            &run.id,
            if resuming {
                "run_resumed"
            } else {
                "run_started"
            },
            None,
            json!({ "workflow_id": run.workflow_id, "version": run.workflow_version }),
        )
        .await?;

        let outcome = self
            .clone()
            .run_loop(&mut run, &definition, &mut state)
            .await;
        match outcome {
            Ok(RunLoopOutcome::Completed(output)) => {
                if let Err(err) = validate_input_schema(
                    definition.config.output_schema.as_ref(),
                    &output,
                    "workflow output",
                ) {
                    return self
                        .fail_run(run, &state, err.to_string(), now_or_now())
                        .await;
                }
                let finished = Utc::now();
                run.status = WorkflowRunStatus::Completed;
                run.output = Some(output.clone());
                run.current_node_id = None;
                run.error = None;
                run.completed_at = Some(finished);
                run.updated_at = finished;
                self.store.update_run(&run).await?;
                self.save_checkpoint(run_id, &state, None, None).await?;
                self.emit_event(&run.id, "run_completed", None, json!({ "output": output }))
                    .await?;
                Ok(run)
            }
            Ok(RunLoopOutcome::Paused(node_id)) => {
                let finished = Utc::now();
                run.status = WorkflowRunStatus::Paused;
                run.current_node_id = Some(node_id.clone());
                run.updated_at = finished;
                self.store.update_run(&run).await?;
                self.save_checkpoint(run_id, &state, Some(node_id.clone()), Some(node_id.clone()))
                    .await?;
                self.emit_event(
                    &run.id,
                    "run_paused",
                    Some(&node_id),
                    json!({ "waiting_node_id": node_id }),
                )
                .await?;
                Ok(run)
            }
            Ok(RunLoopOutcome::Cancelled) => {
                let latest = self.refresh_run(run_id).await?;
                Ok(latest)
            }
            Err(err) => {
                let message = err.to_string();
                if matches!(err, WorkflowRuntimeError::Storage(_)) {
                    // Best-effort failure recording; surface the original error.
                    let _ = self.fail_run(run, &state, message, Utc::now()).await;
                    return Err(err);
                }
                self.fail_run(run, &state, message, Utc::now()).await
            }
        }
    }

    async fn fail_run(
        &self,
        mut run: WorkflowRun,
        state: &RunState,
        message: String,
        at: chrono::DateTime<Utc>,
    ) -> RuntimeResult<WorkflowRun> {
        run.status = WorkflowRunStatus::Failed;
        run.error = Some(message.clone());
        run.current_node_id = None;
        run.completed_at = Some(at);
        run.updated_at = at;
        self.store.update_run(&run).await?;
        let _ = self.save_checkpoint(run.id, state, None, None).await;
        let _ = self
            .emit_event(&run.id, "run_failed", None, json!({ "error": message }))
            .await;
        Ok(run)
    }

    async fn hydrate_state(
        &self,
        run_id: Uuid,
        definition: &WorkflowDefinition,
        state: &mut RunState,
    ) -> RuntimeResult<()> {
        let node_map: HashMap<&str, &NodeDefinition> =
            definition.nodes.iter().map(|n| (n.id(), n)).collect();
        let edges: Vec<&EdgeDefinition> = definition.edges.iter().collect();
        let node_runs = self.store.list_node_runs(run_id).await?;
        for nr in node_runs {
            match nr.status {
                NodeRunStatus::Completed if !state.processed.contains(&nr.node_id) => {
                    let output = nr.output.clone().unwrap_or(Value::Null);
                    state.processed.insert(nr.node_id.clone());
                    state.completed.insert(nr.node_id.clone(), output.clone());
                    state.steps.push(nr.node_id.clone());
                    state.variables.insert("last_output".to_string(), output);
                }
                NodeRunStatus::Skipped => {
                    if !state.processed.contains(&nr.node_id) {
                        state.processed.insert(nr.node_id.clone());
                        state.skipped.insert(nr.node_id.clone());
                    }
                }
                NodeRunStatus::Failed if !state.processed.contains(&nr.node_id) => {
                    state.processed.insert(nr.node_id.clone());
                    state
                        .failed
                        .insert(nr.node_id.clone(), nr.error.clone().unwrap_or_default());
                }
                _ => {}
            }
        }
        // Reconstruct error routes for failed nodes that still have work to do.
        let failed: Vec<(String, String)> = state
            .failed
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (source, error) in failed {
            if state.error_routes.contains_key(&source) {
                continue;
            }
            if let Some(target) = error_route_for(&node_map, &edges, &source) {
                let handler_done =
                    state.completed.contains_key(&target) || state.skipped.contains(&target);
                if handler_done {
                    state.handled_failures.insert(source);
                } else {
                    state.error_routes.insert(source, target);
                }
            } else {
                let _ = error;
            }
        }
        Ok(())
    }

    async fn run_loop(
        self: Arc<Self>,
        run: &mut WorkflowRun,
        definition: &WorkflowDefinition,
        state: &mut RunState,
    ) -> RuntimeResult<RunLoopOutcome> {
        let node_map: HashMap<&str, &NodeDefinition> =
            definition.nodes.iter().map(|n| (n.id(), n)).collect();
        let edges: Vec<&EdgeDefinition> = definition.edges.iter().collect();
        let mut steps = 0usize;

        loop {
            steps += 1;
            if steps > MAX_STEPS {
                return Err(WorkflowRuntimeError::Execution(
                    "workflow exceeded maximum step count".to_string(),
                ));
            }
            let latest = self.refresh_run(run.id).await?;
            if latest.status == WorkflowRunStatus::Cancelled {
                return Ok(RunLoopOutcome::Cancelled);
            }

            let skipped = find_skippable_nodes(&node_map, &edges, state, run);
            if !skipped.is_empty() {
                for node_id in skipped {
                    let node = node_map.get(node_id.as_str()).copied();
                    let node_type = node.map(node_type_name).unwrap_or("unknown");
                    let now = Utc::now();
                    let existing = self.store.get_node_run(run.id, &node_id).await?;
                    let node_run = WorkflowNodeRun {
                        id: existing.as_ref().map(|n| n.id).unwrap_or_else(Uuid::now_v7),
                        run_id: run.id,
                        node_id: node_id.clone(),
                        node_type: node_type.to_string(),
                        status: NodeRunStatus::Skipped,
                        attempt: 0,
                        input: Value::Null,
                        output: None,
                        error: None,
                        started_at: existing.as_ref().map(|n| n.started_at).unwrap_or(now),
                        completed_at: Some(now),
                        updated_at: now,
                    };
                    self.store.upsert_node_run(&node_run).await?;
                    state.processed.insert(node_id.clone());
                    state.skipped.insert(node_id.clone());
                    self.emit_event(&run.id, "node_skipped", Some(&node_id), json!({}))
                        .await?;
                }
                self.save_checkpoint(run.id, state, None, None).await?;
                continue;
            }

            let ready = find_ready_nodes(&node_map, &edges, state, run);
            if ready.is_empty() {
                if let Some((source, error)) = first_unhandled_failure(state) {
                    return Err(WorkflowRuntimeError::Execution(format!(
                        "node {source} failed: {error}"
                    )));
                }
                if let Some(output) = completed_end_output(definition, state) {
                    return Ok(RunLoopOutcome::Completed(output));
                }
                return Err(WorkflowRuntimeError::Execution(
                    "workflow reached a dead end without a completed end node".to_string(),
                ));
            }

            let wait_nodes: Vec<String> = ready
                .iter()
                .filter(|id| matches!(node_map.get(id.as_str()), Some(NodeDefinition::Wait { .. })))
                .cloned()
                .collect();
            let exec_nodes: Vec<String> = ready
                .iter()
                .filter(|id| !wait_nodes.contains(id))
                .cloned()
                .collect();

            if !exec_nodes.is_empty() {
                let mut futures: FuturesUnordered<NodeFuture<'_>> = FuturesUnordered::new();
                for node_id in exec_nodes {
                    let node = (*node_map.get(node_id.as_str()).unwrap()).clone();
                    let input =
                        input_for_node(run, definition, &node_map, &edges, state, &node_id)?;
                    let engine = self.clone();
                    let run_clone = run.clone();
                    let state_clone = state.clone();
                    futures.push(Box::pin(async move {
                        let outcome = engine
                            .execute_node(&run_clone, definition, &node, input, &state_clone)
                            .await;
                        (node_id, outcome)
                    }));
                }

                while let Some((node_id, outcome)) = futures.next().await {
                    match outcome? {
                        NodeOutcome::Completed(output) => {
                            state.processed.insert(node_id.clone());
                            state.skipped.remove(&node_id);
                            state.completed.insert(node_id.clone(), output.clone());
                            state
                                .variables
                                .insert("last_output".to_string(), output.clone());
                            state.steps.push(node_id.clone());
                            let routed_sources: Vec<String> = state
                                .error_routes
                                .iter()
                                .filter(|(_, target)| target.as_str() == node_id.as_str())
                                .map(|(source, _)| source.clone())
                                .collect();
                            for source in routed_sources {
                                state.handled_failures.insert(source);
                            }
                            self.save_checkpoint(run.id, state, None, None).await?;
                        }
                        NodeOutcome::Failed(error) => {
                            state.processed.insert(node_id.clone());
                            state.failed.insert(node_id.clone(), error.clone());
                            let route = error_route_for(&node_map, &edges, &node_id);
                            if let Some(target) = route {
                                state.error_routes.insert(node_id.clone(), target.clone());
                                self.emit_event(
                                    &run.id,
                                    "node_error_routed",
                                    Some(&node_id),
                                    json!({ "error": error, "target": target }),
                                )
                                .await?;
                                self.save_checkpoint(run.id, state, None, None).await?;
                            } else {
                                self.save_checkpoint(run.id, state, None, None).await?;
                                return Err(WorkflowRuntimeError::Execution(format!(
                                    "node {node_id} failed: {error}"
                                )));
                            }
                        }
                    }
                }
                continue;
            }

            if let Some(wait_id) = wait_nodes.first() {
                let node = *node_map.get(wait_id.as_str()).unwrap();
                let input = input_for_node(run, definition, &node_map, &edges, state, wait_id)?;
                let now = Utc::now();
                let existing = self.store.get_node_run(run.id, wait_id).await?;
                let node_run = WorkflowNodeRun {
                    id: existing.as_ref().map(|n| n.id).unwrap_or_else(Uuid::now_v7),
                    run_id: run.id,
                    node_id: wait_id.clone(),
                    node_type: node_type_name(node).to_string(),
                    status: NodeRunStatus::Waiting,
                    attempt: 1,
                    input,
                    output: None,
                    error: None,
                    started_at: existing.as_ref().map(|n| n.started_at).unwrap_or(now),
                    completed_at: None,
                    updated_at: now,
                };
                self.store.upsert_node_run(&node_run).await?;
                let event_type = match node {
                    NodeDefinition::Wait { event_type, .. } => Some(event_type.as_str()),
                    _ => None,
                };
                self.emit_event(
                    &run.id,
                    "node_waiting",
                    Some(wait_id.as_str()),
                    json!({ "event_type": event_type }),
                )
                .await?;
                return Ok(RunLoopOutcome::Paused(wait_id.clone()));
            }
        }
    }

    async fn execute_node(
        self: &Arc<Self>,
        run: &WorkflowRun,
        definition: &WorkflowDefinition,
        node: &NodeDefinition,
        input: Value,
        state: &RunState,
    ) -> RuntimeResult<NodeOutcome> {
        let node_id = node.id().to_string();
        let node_cfg = node_config(node);
        if let Err(err) = validate_input_schema(
            node_cfg.input_schema.as_ref(),
            &input,
            &format!("node {node_id} input"),
        ) {
            let now = Utc::now();
            let existing = self.store.get_node_run(run.id, &node_id).await?;
            let node_run = WorkflowNodeRun {
                id: existing.as_ref().map(|n| n.id).unwrap_or_else(Uuid::now_v7),
                run_id: run.id,
                node_id: node_id.clone(),
                node_type: node_type_name(node).to_string(),
                status: NodeRunStatus::Failed,
                attempt: 1,
                input,
                output: None,
                error: Some(err.to_string()),
                started_at: existing.as_ref().map(|n| n.started_at).unwrap_or(now),
                completed_at: Some(now),
                updated_at: now,
            };
            self.store.upsert_node_run(&node_run).await?;
            let _ = self
                .emit_event(
                    &run.id,
                    "node_failed",
                    Some(&node_id),
                    json!({ "error": err.to_string(), "attempt": 1 }),
                )
                .await;
            return Ok(NodeOutcome::Failed(err.to_string()));
        }

        let now = Utc::now();
        let existing = self.store.get_node_run(run.id, &node_id).await?;
        let node_run_id = existing.as_ref().map(|n| n.id).unwrap_or_else(Uuid::now_v7);
        let started_at = existing.as_ref().map(|n| n.started_at).unwrap_or(now);
        let mut node_run = WorkflowNodeRun {
            id: node_run_id,
            run_id: run.id,
            node_id: node_id.clone(),
            node_type: node_type_name(node).to_string(),
            status: NodeRunStatus::Running,
            attempt: existing.as_ref().map(|n| n.attempt).unwrap_or(0).max(1),
            input: input.clone(),
            output: None,
            error: None,
            started_at,
            completed_at: None,
            updated_at: now,
        };
        self.store.upsert_node_run(&node_run).await?;
        self.emit_event(
            &run.id,
            "node_started",
            Some(&node_id),
            json!({ "node_type": node_type_name(node), "input": input }),
        )
        .await?;

        let max_retries = effective_retries(node_cfg, definition);
        let retry_policy = effective_retry_policy(node_cfg, definition);
        let timeout_ms = node_cfg
            .timeout_ms
            .or(Some(definition.config.default_timeout_ms))
            .filter(|v| *v > 0)
            .unwrap_or(DEFAULT_NODE_TIMEOUT_MS);
        let mut last_error = String::new();
        let mut attempt = 0u32;

        for idx in 0..=max_retries {
            attempt += 1;
            node_run.attempt = attempt;
            let dispatch = self.dispatch_node(run, node, input.clone(), state, attempt);
            let result =
                match tokio::time::timeout(Duration::from_millis(timeout_ms), dispatch).await {
                    Ok(result) => result,
                    Err(_) => Err(format!("node {node_id} timed out after {timeout_ms}ms")),
                };
            match result {
                Ok(mut output) => {
                    if let Some(schema) = &node_cfg.output_schema {
                        if let Value::String(text) = &output
                            && let Ok(parsed) = serde_json::from_str::<Value>(text)
                        {
                            output = parsed;
                        }
                        if let Err(err) = validate_schema_value(schema, &output) {
                            last_error = format!("output schema violation: {err}");
                            if idx < max_retries {
                                let _ = self
                                    .emit_event(
                                        &run.id,
                                        "node_retry",
                                        Some(&node_id),
                                        json!({ "attempt": attempt, "error": last_error }),
                                    )
                                    .await;
                                sleep_retry(&retry_policy, idx).await;
                            }
                            continue;
                        }
                    }
                    node_run.status = NodeRunStatus::Completed;
                    node_run.attempt = attempt;
                    node_run.output = Some(output.clone());
                    node_run.error = None;
                    node_run.completed_at = Some(Utc::now());
                    node_run.updated_at = Utc::now();
                    self.store.upsert_node_run(&node_run).await?;
                    self.emit_event(
                        &run.id,
                        "node_completed",
                        Some(&node_id),
                        json!({ "output": output, "attempt": attempt }),
                    )
                    .await?;
                    return Ok(NodeOutcome::Completed(output));
                }
                Err(err) => {
                    last_error = err;
                    if idx < max_retries {
                        let _ = self
                            .emit_event(
                                &run.id,
                                "node_retry",
                                Some(&node_id),
                                json!({ "attempt": attempt, "error": last_error }),
                            )
                            .await;
                        sleep_retry(&retry_policy, idx).await;
                    }
                }
            }
        }

        node_run.status = NodeRunStatus::Failed;
        node_run.attempt = attempt;
        node_run.error = Some(last_error.clone());
        node_run.completed_at = Some(Utc::now());
        node_run.updated_at = Utc::now();
        self.store.upsert_node_run(&node_run).await?;
        self.emit_event(
            &run.id,
            "node_failed",
            Some(&node_id),
            json!({ "error": last_error, "attempt": attempt }),
        )
        .await?;
        Ok(NodeOutcome::Failed(last_error))
    }

    async fn dispatch_node(
        self: &Arc<Self>,
        run: &WorkflowRun,
        node: &NodeDefinition,
        input: Value,
        state: &RunState,
        attempt: u32,
    ) -> Result<Value, String> {
        let ctx = EvalContext {
            tenant_id: run.tenant_id,
            user_id: run.created_by,
            run_id: run.id,
            workflow_id: run.workflow_id.clone(),
            node_id: node.id().to_string(),
            input: input.clone(),
            run_input: run.input.clone(),
            variables: state.variables.clone(),
            completed: state.completed.clone(),
        };
        match node {
            NodeDefinition::Start { .. } | NodeDefinition::End { .. } => Ok(input),
            NodeDefinition::Task { executor, .. } => {
                self.execute_task_def(&ctx, executor, attempt).await
            }
            NodeDefinition::Loop {
                body,
                condition,
                max_iterations,
                ..
            } => {
                self.execute_loop(&ctx, body, condition, *max_iterations, attempt)
                    .await
            }
            NodeDefinition::LlmAgent {
                agent,
                prompt_template,
                ..
            } => {
                let agent_id = match agent {
                    AgentRef::Registry { agent_id } => agent_id.clone(),
                    AgentRef::Inline(cfg) => cfg.model.clone(),
                };
                let agents = self.agents.read().await;
                let Some(handler) = agents.get(&agent_id).cloned() else {
                    return Err(format!("agent '{agent_id}' is not registered"));
                };
                drop(agents);
                handler
                    .invoke(WorkflowAgentContext {
                        agent_id,
                        prompt_template: prompt_template.clone(),
                        input,
                        variables: state.variables.clone(),
                        tenant_id: run.tenant_id,
                        user_id: run.created_by,
                        run_id: run.id,
                        node_id: node.id().to_string(),
                    })
                    .await
            }
            NodeDefinition::Condition { condition, .. } => {
                Ok(Value::Bool(eval_condition(condition, &ctx)?))
            }
            NodeDefinition::Parallel { .. } | NodeDefinition::Join { .. } => Ok(input),
            NodeDefinition::Transform { transform, .. } => eval_transform(transform, &ctx),
            NodeDefinition::SubWorkflow { workflow_id, .. } => {
                self.execute_subworkflow(run, node.id(), workflow_id, input)
                    .await
            }
            NodeDefinition::Wait { .. } => Ok(input),
        }
    }

    async fn execute_task_def(
        self: &Arc<Self>,
        ctx: &EvalContext,
        executor: &TaskExecutorDef,
        attempt: u32,
    ) -> Result<Value, String> {
        let idempotency_key = format!("wf:{}:{}", ctx.run_id, ctx.node_id);
        match executor {
            TaskExecutorDef::None => Ok(ctx.input.clone()),
            TaskExecutorDef::Function { function } => {
                let functions = self.functions.read().await;
                let Some(handler) = functions.get(function).cloned() else {
                    return Err(format!("function '{function}' is not registered"));
                };
                drop(functions);
                handler(TaskCallContext {
                    tenant_id: ctx.tenant_id,
                    user_id: ctx.user_id,
                    run_id: ctx.run_id,
                    workflow_id: ctx.workflow_id.clone(),
                    node_id: ctx.node_id.clone(),
                    input: ctx.input.clone(),
                    variables: ctx.variables.clone(),
                    idempotency_key,
                    attempt,
                })
                .await
            }
            TaskExecutorDef::Script { script } => eval_rhai(script, ctx),
            TaskExecutorDef::Http {
                url,
                method,
                headers,
                body,
                timeout_ms,
            } => {
                let url = render_template_string(url, ctx)?;
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return Err("HTTP task url must start with http:// or https://".to_string());
                }
                let method_name = method
                    .as_deref()
                    .unwrap_or("GET")
                    .trim()
                    .to_ascii_uppercase();
                let method = reqwest::Method::from_bytes(method_name.as_bytes())
                    .map_err(|e| format!("invalid HTTP method: {e}"))?;
                let mut request = self.http.request(method.clone(), &url);
                for (key, value) in headers {
                    request = request.header(key, render_template_string(value, ctx)?);
                }
                if !matches!(method, reqwest::Method::GET | reqwest::Method::HEAD) {
                    request = request.header("Idempotency-Key", &idempotency_key);
                }
                if let Some(body) = body
                    && !matches!(method, reqwest::Method::GET | reqwest::Method::HEAD)
                {
                    let rendered = render_value(body, ctx)?;
                    match rendered {
                        Value::String(text) => {
                            request = request
                                .header(reqwest::header::CONTENT_TYPE, "text/plain; charset=utf-8")
                                .body(text);
                        }
                        other => {
                            request = request.json(&other);
                        }
                    }
                }
                let timeout = timeout_ms.unwrap_or(30_000).max(1);
                let response = tokio::time::timeout(Duration::from_millis(timeout), request.send())
                    .await
                    .map_err(|_| format!("HTTP task timed out after {timeout}ms"))?
                    .map_err(|e| format!("HTTP task failed: {e}"))?;
                let status = response.status();
                let text = response
                    .text()
                    .await
                    .map_err(|e| format!("failed to read HTTP response: {e}"))?;
                if !status.is_success() {
                    let snippet: String = text.chars().take(512).collect();
                    return Err(format!("HTTP task returned {status}: {snippet}"));
                }
                if text.len() > 4 * 1024 * 1024 {
                    return Err("HTTP response exceeds 4 MiB limit".to_string());
                }
                if let Ok(json) = serde_json::from_str::<Value>(&text) {
                    Ok(json)
                } else {
                    Ok(Value::String(text))
                }
            }
            TaskExecutorDef::Sql {
                data_source_id,
                query,
                params,
                mode,
                max_rows,
                timeout_ms,
            } => {
                let executor = self.sql.read().clone().ok_or_else(|| {
                    "SQL executor is not configured for this workflow runtime".to_string()
                })?;
                let data_source_id: Uuid = data_source_id
                    .parse()
                    .map_err(|_| format!("invalid data_source_id '{data_source_id}'"))?;
                let query = render_template_string(query, ctx)?;
                let mut rendered_params = Vec::with_capacity(params.len());
                for param in params {
                    rendered_params.push(render_value(param, ctx)?);
                }
                let mode = match mode.unwrap_or(SqlTaskMode::Read) {
                    SqlTaskMode::Read => SqlMode::Read,
                    SqlTaskMode::Write => SqlMode::Write,
                };
                let request = SqlRequest {
                    tenant_id: ctx.tenant_id,
                    data_source_id,
                    statement: SqlStatement {
                        query,
                        params: rendered_params,
                    },
                    mode,
                    max_rows: *max_rows,
                    timeout_ms: *timeout_ms,
                    idempotency_key: if mode == SqlMode::Write {
                        Some(idempotency_key)
                    } else {
                        None
                    },
                };
                let result = executor.execute(request).await.map_err(|e| e.to_string())?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            }
            TaskExecutorDef::Tool {
                tool_name,
                arguments,
                permissions,
                approval,
                timeout_ms,
                outbox_topic,
            } => {
                let plugin = self.tool_plugin.read().clone().ok_or_else(|| {
                    "tool plugin is not configured for this workflow runtime".to_string()
                })?;
                let tool_name = tool_name.trim();
                if tool_name.is_empty() {
                    return Err("tool task name must not be empty".to_string());
                }
                let arguments = render_value(arguments, ctx)?;
                let mut tool_ctx = ToolContext::new()
                    .with_tenant(ctx.tenant_id.to_string())
                    .with_run(ctx.run_id.to_string())
                    .with_node(ctx.node_id.clone())
                    .with_task(ctx.workflow_id.clone())
                    .with_tool_call(format!("{idempotency_key}:{attempt}"))
                    .with_idempotency_key(idempotency_key.clone())
                    .with_approval_status(approval.unwrap_or(ToolApprovalStatus::NotRequired))
                    .with_permissions(permissions.iter().cloned())
                    .with_metadata("attempt", json!(attempt))
                    .with_metadata("workflow_id", json!(ctx.workflow_id));
                if let Some(user_id) = ctx.user_id {
                    tool_ctx = tool_ctx.with_user(user_id.to_string());
                }
                if let Some(timeout_ms) = timeout_ms {
                    if *timeout_ms == 0 {
                        return Err("tool task timeout_ms must be greater than zero".to_string());
                    }
                    tool_ctx = tool_ctx.with_timeout(Duration::from_millis(*timeout_ms));
                }
                if let Some(topic) = outbox_topic {
                    let topic = render_template_string(topic, ctx)?;
                    if topic.trim().is_empty() {
                        return Err("tool task outbox_topic must not be empty".to_string());
                    }
                    let key = plugin
                        .governor()
                        .map(|g| g.config().auto_outbox_topic_key.clone())
                        .unwrap_or_else(|| "outbox_topic".to_string());
                    tool_ctx = tool_ctx.with_metadata(key, Value::String(topic));
                }

                let mut plugin = (*plugin).clone();
                if let Some(governor) = self.governor.read().clone() {
                    plugin.set_governor(governor);
                }
                let call = ToolCall {
                    name: tool_name.to_string(),
                    arguments,
                    call_id: format!("{idempotency_key}:{attempt}"),
                };
                let result = plugin
                    .call_tool_with_context(call, &tool_ctx)
                    .await
                    .map_err(|e| e.to_string())?;
                if result.success {
                    Ok(result.result)
                } else {
                    Err(result
                        .error
                        .unwrap_or_else(|| format!("tool '{tool_name}' execution failed")))
                }
            }
        }
    }

    async fn execute_loop(
        self: &Arc<Self>,
        ctx: &EvalContext,
        body: &TaskExecutorDef,
        condition: &LoopConditionDef,
        max_iterations: u32,
        attempt: u32,
    ) -> Result<Value, String> {
        let max_iterations = if max_iterations == 0 {
            1000
        } else {
            max_iterations.min(10_000)
        };
        let mut current = ctx.input.clone();
        let mut iterations = 0u32;
        let mut collected = Vec::new();
        loop {
            let should_run = match condition {
                LoopConditionDef::Count { max } => iterations < (*max).min(max_iterations),
                LoopConditionDef::While { expr } => {
                    if iterations >= max_iterations {
                        false
                    } else {
                        let mut c = ctx.clone();
                        c.input = current.clone();
                        eval_condition_expr(expr, &c)?
                    }
                }
                LoopConditionDef::Until { expr } => {
                    if iterations >= max_iterations {
                        false
                    } else {
                        let mut c = ctx.clone();
                        c.input = current.clone();
                        !eval_condition_expr(expr, &c)?
                    }
                }
            };
            if !should_run {
                break;
            }
            let mut iter_ctx = ctx.clone();
            iter_ctx.input = current.clone();
            let output = self.execute_task_def(&iter_ctx, body, attempt).await?;
            current = output.clone();
            collected.push(output);
            iterations += 1;
            if matches!(condition, LoopConditionDef::Count { max } if iterations >= *max) {
                break;
            }
        }
        if collected.len() > 1 {
            Ok(json!({ "iterations": collected.len(), "output": current }))
        } else if collected.len() == 1 {
            Ok(collected.pop().unwrap_or(current))
        } else {
            Ok(current)
        }
    }

    async fn execute_subworkflow(
        self: &Arc<Self>,
        parent: &WorkflowRun,
        parent_node_id: &str,
        workflow_id: &str,
        input: Value,
    ) -> Result<Value, String> {
        let record = self
            .store
            .get_active_definition(parent.tenant_id, workflow_id)
            .await
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("sub-workflow '{workflow_id}' not found"))?;
        let definition: WorkflowDefinition = serde_json::from_value(record.definition)
            .map_err(|e| format!("invalid sub-workflow definition: {e}"))?;
        validate_input_schema(
            definition.config.input_schema.as_ref(),
            &input,
            "sub-workflow input",
        )
        .map_err(|e| e.to_string())?;
        let key = format!("sub:{}:{}", parent.id, parent_node_id);
        let child = if let Some(existing) = self
            .store
            .find_run_by_idempotency(parent.tenant_id, &key)
            .await
            .map_err(|e| e.to_string())?
        {
            existing
        } else {
            let now = Utc::now();
            let child = WorkflowRun {
                id: Uuid::now_v7(),
                tenant_id: parent.tenant_id,
                workflow_id: workflow_id.to_string(),
                workflow_version: record.version,
                status: WorkflowRunStatus::Pending,
                input,
                output: None,
                current_node_id: None,
                error: None,
                idempotency_key: Some(key),
                created_by: parent.created_by,
                created_at: now,
                started_at: None,
                completed_at: None,
                updated_at: now,
            };
            self.store
                .create_run(&child)
                .await
                .map_err(|e| e.to_string())?
        };
        let finished = self
            .clone()
            .run_boxed(child.id)
            .await
            .map_err(|e| e.to_string())?;
        match finished.status {
            WorkflowRunStatus::Completed => Ok(finished.output.unwrap_or(Value::Null)),
            WorkflowRunStatus::Failed => Err(finished
                .error
                .unwrap_or_else(|| "sub-workflow failed".to_string())),
            WorkflowRunStatus::Paused => Err(
                "sub-workflow paused waiting for external input, which is not supported inline"
                    .to_string(),
            ),
            other => Err(format!(
                "sub-workflow ended in unexpected status {}",
                other.as_str()
            )),
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Graph helpers
// ─────────────────────────────────────────────────────────────────────────────

fn input_for_node(
    run: &WorkflowRun,
    _definition: &WorkflowDefinition,
    node_map: &HashMap<&str, &NodeDefinition>,
    edges: &[&EdgeDefinition],
    state: &RunState,
    node_id: &str,
) -> RuntimeResult<Value> {
    let node = node_map
        .get(node_id)
        .ok_or_else(|| WorkflowRuntimeError::Validation(format!("node {node_id} missing")))?;
    if matches!(node, NodeDefinition::Start { .. }) {
        return Ok(run.input.clone());
    }
    if let Some((source, _)) = state
        .error_routes
        .iter()
        .find(|(_, target)| target.as_str() == node_id)
        && let Some(error) = state.failed.get(source)
    {
        return Ok(json!({
            "error": error,
            "node_id": source,
            "output": state.completed.get(source).cloned().unwrap_or(Value::Null),
        }));
    }
    let incoming: Vec<&EdgeDefinition> = edges
        .iter()
        .copied()
        .filter(|e| e.to == node_id && e.from != node_id)
        .collect();
    let active_outputs: Vec<(String, Value)> = incoming
        .iter()
        .filter(|e| edge_active(e, node_map, edges, state, run))
        .filter_map(|e| {
            state
                .completed
                .get(&e.from)
                .map(|output| (e.from.clone(), output.clone()))
        })
        .collect();
    if matches!(node, NodeDefinition::Join { .. }) {
        let wait_for: Vec<String> = match node {
            NodeDefinition::Join { wait_for, .. } => wait_for.clone(),
            _ => Vec::new(),
        };
        let mut map = Map::new();
        if wait_for.is_empty() {
            for (id, output) in active_outputs {
                map.insert(id, output);
            }
        } else {
            for id in wait_for {
                if let Some(output) = state.completed.get(&id) {
                    map.insert(id, output.clone());
                }
            }
        }
        return Ok(Value::Object(map));
    }
    if active_outputs.len() == 1 {
        return Ok(active_outputs[0].1.clone());
    }
    if active_outputs.is_empty() {
        return Ok(Value::Null);
    }
    let mut map = Map::new();
    for (id, output) in active_outputs {
        map.insert(id, output);
    }
    Ok(Value::Object(map))
}

fn find_skippable_nodes(
    node_map: &HashMap<&str, &NodeDefinition>,
    edges: &[&EdgeDefinition],
    state: &RunState,
    run: &WorkflowRun,
) -> Vec<String> {
    let mut temp = state.clone();
    let mut result = Vec::new();
    loop {
        let mut changed = false;
        for (node_id, node) in node_map {
            if temp.processed.contains(*node_id) {
                continue;
            }
            if matches!(node, NodeDefinition::Start { .. }) {
                continue;
            }
            // Nodes targeted by an active error/compensation route must run.
            if state.error_routes.values().any(|t| t == *node_id) {
                continue;
            }
            let incoming: Vec<&EdgeDefinition> = edges
                .iter()
                .copied()
                .filter(|e| e.to == *node_id && e.from != *node_id)
                .collect();
            if incoming.is_empty() {
                continue;
            }
            let has_pending = incoming
                .iter()
                .any(|edge| !temp.processed.contains(&edge.from));
            if has_pending {
                continue;
            }
            let any_active = incoming
                .iter()
                .any(|edge| edge_active(edge, node_map, edges, &temp, run));
            if !any_active {
                temp.processed.insert((*node_id).to_string());
                temp.skipped.insert((*node_id).to_string());
                result.push((*node_id).to_string());
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    result
}

fn find_ready_nodes(
    node_map: &HashMap<&str, &NodeDefinition>,
    edges: &[&EdgeDefinition],
    state: &RunState,
    run: &WorkflowRun,
) -> Vec<String> {
    let mut ready = Vec::new();
    for (node_id, node) in node_map {
        if state.processed.contains(*node_id) {
            continue;
        }
        // A node targeted by an active error/compensation route bypasses its
        // normal incoming edges and becomes ready immediately.
        if state.error_routes.values().any(|t| t == *node_id) {
            ready.push((*node_id).to_string());
            continue;
        }
        let incoming: Vec<&EdgeDefinition> = edges
            .iter()
            .copied()
            .filter(|e| e.to == *node_id && e.from != *node_id)
            .collect();
        if incoming.is_empty() {
            if matches!(node, NodeDefinition::Start { .. }) {
                ready.push((*node_id).to_string());
            }
            continue;
        }
        if incoming
            .iter()
            .any(|edge| !state.processed.contains(&edge.from))
        {
            continue;
        }
        if !incoming
            .iter()
            .any(|edge| edge_active(edge, node_map, edges, state, run))
        {
            continue;
        }
        if let NodeDefinition::Join { wait_for, .. } = node
            && !wait_for.is_empty()
        {
            let all_resolved = wait_for.iter().all(|id| state.processed.contains(id));
            if !all_resolved {
                continue;
            }
        }
        ready.push((*node_id).to_string());
    }
    ready.sort();
    ready
}

fn edge_is_error(edge: &EdgeDefinition) -> bool {
    matches!(
        edge.edge_type.as_deref(),
        Some("error") | Some("compensation")
    )
}

fn edge_is_default(edge: &EdgeDefinition) -> bool {
    edge.edge_type.as_deref() == Some("default")
}

fn edge_condition(edge: &EdgeDefinition) -> Option<&str> {
    edge.condition
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
}

fn edge_active(
    edge: &EdgeDefinition,
    node_map: &HashMap<&str, &NodeDefinition>,
    edges: &[&EdgeDefinition],
    state: &RunState,
    run: &WorkflowRun,
) -> bool {
    if edge_is_error(edge) {
        return state
            .error_routes
            .get(&edge.from)
            .map(|target| target == &edge.to)
            .unwrap_or(false);
    }
    if edge_is_default(edge) {
        if !state.completed.contains_key(&edge.from) {
            return false;
        }
        let any_explicit = edges.iter().any(|other| {
            other.from == edge.from
                && other.to != edge.from
                && !edge_is_default(other)
                && !edge_is_error(other)
                && edge_active(other, node_map, edges, state, run)
        });
        return !any_explicit;
    }
    let Some(source_output) = state.completed.get(&edge.from) else {
        return false;
    };
    let condition = edge_condition(edge);
    let source_is_condition = matches!(
        node_map.get(edge.from.as_str()),
        Some(NodeDefinition::Condition { .. })
    );
    if source_is_condition {
        let branch = branch_of(source_output);
        if let Some(cond) = condition {
            return match cond {
                "true" => branch == Some(true),
                "false" => branch == Some(false),
                expr => eval_condition_with_state(expr, &edge.from, state, run).unwrap_or(false),
            };
        }
        // An unlabeled edge from a condition node acts as the default branch
        // when no explicit true/false edge is active.
        let branch_label = if branch == Some(true) {
            "true"
        } else {
            "false"
        };
        let has_explicit_branch = edges.iter().any(|other| {
            other.from == edge.from
                && other.to != edge.from
                && edge_condition(other) == Some(branch_label)
        });
        return !has_explicit_branch;
    }
    match condition {
        None => true,
        Some(expr) => eval_condition_with_state(expr, &edge.from, state, run).unwrap_or(false),
    }
}

fn eval_condition_with_state(
    expr: &str,
    source: &str,
    state: &RunState,
    run: &WorkflowRun,
) -> Result<bool, String> {
    let ctx = EvalContext {
        tenant_id: run.tenant_id,
        user_id: run.created_by,
        run_id: run.id,
        workflow_id: run.workflow_id.clone(),
        node_id: source.to_string(),
        input: state.completed.get(source).cloned().unwrap_or(Value::Null),
        run_input: run.input.clone(),
        variables: state.variables.clone(),
        completed: state.completed.clone(),
    };
    eval_condition_expr(expr, &ctx)
}

fn branch_of(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(v) => Some(*v),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        _ => None,
    }
}

fn error_route_for(
    node_map: &HashMap<&str, &NodeDefinition>,
    edges: &[&EdgeDefinition],
    node_id: &str,
) -> Option<String> {
    if let Some(node) = node_map.get(node_id)
        && let Some(target) = &node_config(node).on_error
        && !target.trim().is_empty()
    {
        return Some(target.clone());
    }
    edges
        .iter()
        .copied()
        .find(|edge| edge.from == node_id && edge_is_error(edge))
        .map(|edge| edge.to.clone())
}

fn first_unhandled_failure(state: &RunState) -> Option<(String, String)> {
    state
        .failed
        .iter()
        .find(|(source, _)| !state.handled_failures.contains(*source))
        .map(|(source, error)| (source.clone(), error.clone()))
}

fn completed_end_output(definition: &WorkflowDefinition, state: &RunState) -> Option<Value> {
    definition.nodes.iter().find_map(|node| match node {
        NodeDefinition::End { id, .. } => state.completed.get(id).cloned(),
        _ => None,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Validation helpers
// ─────────────────────────────────────────────────────────────────────────────

fn validate_definition(definition: &WorkflowDefinition) -> RuntimeResult<()> {
    if definition.metadata.id.trim().is_empty() {
        return Err(WorkflowRuntimeError::Validation(
            "workflow metadata.id must not be empty".to_string(),
        ));
    }
    if definition.metadata.name.trim().is_empty() {
        return Err(WorkflowRuntimeError::Validation(
            "workflow metadata.name must not be empty".to_string(),
        ));
    }
    let mut ids: HashSet<&str> = HashSet::new();
    let mut start = 0usize;
    let mut end = 0usize;
    for node in &definition.nodes {
        let id = node.id();
        if id.trim().is_empty() {
            return Err(WorkflowRuntimeError::Validation(
                "node id must not be empty".to_string(),
            ));
        }
        if !ids.insert(id) {
            return Err(WorkflowRuntimeError::Validation(format!(
                "duplicate node id: {id}"
            )));
        }
        match node {
            NodeDefinition::Start { .. } => start += 1,
            NodeDefinition::End { .. } => end += 1,
            NodeDefinition::SubWorkflow { workflow_id, .. } if workflow_id.trim().is_empty() => {
                return Err(WorkflowRuntimeError::Validation(format!(
                    "sub-workflow node {id} requires workflow_id"
                )));
            }
            NodeDefinition::Task { executor, .. } => match executor {
                TaskExecutorDef::Sql {
                    data_source_id,
                    query,
                    ..
                } => {
                    if data_source_id.parse::<Uuid>().is_err() {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "node {id} has invalid SQL data_source_id '{data_source_id}'"
                        )));
                    }
                    if query.trim().is_empty() {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "node {id} SQL query must not be empty"
                        )));
                    }
                }
                TaskExecutorDef::Function { function } if function.trim().is_empty() => {
                    return Err(WorkflowRuntimeError::Validation(format!(
                        "node {id} function name must not be empty"
                    )));
                }
                TaskExecutorDef::Tool {
                    tool_name,
                    timeout_ms,
                    ..
                } => {
                    if tool_name.trim().is_empty() {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "node {id} tool name must not be empty"
                        )));
                    }
                    if matches!(timeout_ms, Some(0)) {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "node {id} tool timeout_ms must be greater than zero"
                        )));
                    }
                }
                _ => {}
            },
            NodeDefinition::Loop { body, .. } => {
                if let TaskExecutorDef::Sql { data_source_id, .. } = body
                    && data_source_id.parse::<Uuid>().is_err()
                {
                    return Err(WorkflowRuntimeError::Validation(format!(
                        "loop node {id} has invalid SQL data_source_id '{data_source_id}'"
                    )));
                }
                if let TaskExecutorDef::Tool {
                    tool_name,
                    timeout_ms,
                    ..
                } = body
                {
                    if tool_name.trim().is_empty() {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "loop node {id} tool name must not be empty"
                        )));
                    }
                    if matches!(timeout_ms, Some(0)) {
                        return Err(WorkflowRuntimeError::Validation(format!(
                            "loop node {id} tool timeout_ms must be greater than zero"
                        )));
                    }
                }
            }
            _ => {}
        }
        let cfg = node_config(node);
        if let Some(schema) = &cfg.input_schema {
            compile_schema(schema).map_err(|e| {
                WorkflowRuntimeError::Validation(format!("node {id} input_schema is invalid: {e}"))
            })?;
        }
        if let Some(schema) = &cfg.output_schema {
            compile_schema(schema).map_err(|e| {
                WorkflowRuntimeError::Validation(format!("node {id} output_schema is invalid: {e}"))
            })?;
        }
        if let Some(target) = cfg.on_error.as_deref().map(str::trim) {
            if target.is_empty() {
                return Err(WorkflowRuntimeError::Validation(format!(
                    "node {id} on_error must not be empty"
                )));
            }
            if target == id {
                return Err(WorkflowRuntimeError::Validation(format!(
                    "node {id} on_error cannot reference itself"
                )));
            }
        }
    }
    if start == 0 {
        return Err(WorkflowRuntimeError::Validation(
            "workflow must contain a start node".to_string(),
        ));
    }
    if end == 0 {
        return Err(WorkflowRuntimeError::Validation(
            "workflow must contain an end node".to_string(),
        ));
    }
    for edge in &definition.edges {
        if !ids.contains(edge.from.as_str()) || !ids.contains(edge.to.as_str()) {
            return Err(WorkflowRuntimeError::Validation(format!(
                "edge references unknown node: {} -> {}",
                edge.from, edge.to
            )));
        }
        if let Some(edge_type) = edge.edge_type.as_deref()
            && !matches!(
                edge_type,
                "normal" | "conditional" | "error" | "compensation" | "default"
            )
        {
            return Err(WorkflowRuntimeError::Validation(format!(
                "unknown edge_type '{edge_type}'"
            )));
        }
    }
    for node in &definition.nodes {
        let id = node.id();
        if let Some(target) = node_config(node).on_error.as_deref().map(str::trim)
            && !target.is_empty()
            && !ids.contains(target)
        {
            return Err(WorkflowRuntimeError::Validation(format!(
                "node {id} on_error references unknown node '{target}'"
            )));
        }
        if let NodeDefinition::Join { wait_for, .. } = node {
            for target in wait_for {
                if !ids.contains(target.as_str()) {
                    return Err(WorkflowRuntimeError::Validation(format!(
                        "join node {id} wait_for references unknown node '{target}'"
                    )));
                }
            }
        }
        if let NodeDefinition::LlmAgent {
            agent: AgentRef::Registry { agent_id },
            ..
        } = node
            && agent_id.trim().is_empty()
        {
            return Err(WorkflowRuntimeError::Validation(format!(
                "agent node {id} has empty agent_id"
            )));
        }
    }
    if let Some(schema) = &definition.config.input_schema {
        compile_schema(schema).map_err(|e| {
            WorkflowRuntimeError::Validation(format!("workflow input_schema invalid: {e}"))
        })?;
    }
    if let Some(schema) = &definition.config.output_schema {
        compile_schema(schema).map_err(|e| {
            WorkflowRuntimeError::Validation(format!("workflow output_schema invalid: {e}"))
        })?;
    }
    Ok(())
}

fn compile_schema(schema: &Value) -> Result<(), String> {
    jsonschema::JSONSchema::compile(schema)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

fn validate_schema_value(schema: &Value, value: &Value) -> Result<(), String> {
    let compiled = jsonschema::JSONSchema::compile(schema).map_err(|e| e.to_string())?;
    if let Err(errors) = compiled.validate(value) {
        let messages: Vec<String> = errors.map(|e| e.to_string()).collect();
        return Err(messages.join("; "));
    }
    Ok(())
}

fn validate_input_schema(schema: Option<&Value>, value: &Value, label: &str) -> RuntimeResult<()> {
    if let Some(schema) = schema {
        validate_schema_value(schema, value).map_err(|e| {
            WorkflowRuntimeError::InvalidInput(format!("{label} failed validation: {e}"))
        })?;
    }
    Ok(())
}

fn node_config(node: &NodeDefinition) -> &NodeConfigDef {
    match node {
        NodeDefinition::Start { .. } | NodeDefinition::End { .. } => static_empty_config(),
        NodeDefinition::Task { config, .. }
        | NodeDefinition::LlmAgent { config, .. }
        | NodeDefinition::Condition { config, .. }
        | NodeDefinition::Parallel { config, .. }
        | NodeDefinition::Join { config, .. }
        | NodeDefinition::Loop { config, .. }
        | NodeDefinition::Transform { config, .. }
        | NodeDefinition::SubWorkflow { config, .. }
        | NodeDefinition::Wait { config, .. } => config,
    }
}

fn static_empty_config() -> &'static NodeConfigDef {
    static EMPTY: std::sync::OnceLock<NodeConfigDef> = std::sync::OnceLock::new();
    EMPTY.get_or_init(NodeConfigDef::default)
}

fn effective_retries(node_cfg: &NodeConfigDef, definition: &WorkflowDefinition) -> u32 {
    if let Some(max) = node_cfg.max_retries {
        return max.min(20);
    }
    node_cfg
        .retry_policy
        .as_ref()
        .or(definition.config.retry_policy.as_ref())
        .map(|p| p.max_retries.min(20))
        .unwrap_or(0)
}

fn effective_retry_policy(
    node_cfg: &NodeConfigDef,
    definition: &WorkflowDefinition,
) -> DslRetryPolicy {
    node_cfg
        .retry_policy
        .clone()
        .or_else(|| definition.config.retry_policy.clone())
        .unwrap_or(DslRetryPolicy {
            max_retries: 0,
            retry_delay_ms: 100,
            exponential_backoff: true,
            max_delay_ms: 5_000,
        })
}

async fn sleep_retry(policy: &DslRetryPolicy, attempt: u32) {
    let delay = if policy.exponential_backoff {
        let factor = 2u64.saturating_pow(attempt.min(20));
        policy
            .retry_delay_ms
            .saturating_mul(factor)
            .min(policy.max_delay_ms)
    } else {
        policy.retry_delay_ms
    };
    if delay > 0 {
        tokio::time::sleep(Duration::from_millis(delay.min(30_000))).await;
    }
}

fn node_type_name(node: &NodeDefinition) -> &'static str {
    match node {
        NodeDefinition::Start { .. } => "start",
        NodeDefinition::End { .. } => "end",
        NodeDefinition::Task { .. } => "task",
        NodeDefinition::LlmAgent { .. } => "llm_agent",
        NodeDefinition::Condition { .. } => "condition",
        NodeDefinition::Parallel { .. } => "parallel",
        NodeDefinition::Join { .. } => "join",
        NodeDefinition::Loop { .. } => "loop",
        NodeDefinition::Transform { .. } => "transform",
        NodeDefinition::SubWorkflow { .. } => "sub_workflow",
        NodeDefinition::Wait { .. } => "wait",
    }
}

fn definition_version(definition: &WorkflowDefinition) -> String {
    definition
        .metadata
        .version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("1")
        .to_string()
}

fn now_or_now() -> chrono::DateTime<Utc> {
    Utc::now()
}

// ─────────────────────────────────────────────────────────────────────────────
// State, templates, Rhai and transforms
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct RunState {
    #[serde(default)]
    completed: HashMap<String, Value>,
    #[serde(default)]
    skipped: HashSet<String>,
    #[serde(default)]
    failed: HashMap<String, String>,
    #[serde(default)]
    handled_failures: HashSet<String>,
    #[serde(default)]
    error_routes: HashMap<String, String>,
    #[serde(default)]
    processed: HashSet<String>,
    #[serde(default)]
    variables: HashMap<String, Value>,
    #[serde(default)]
    steps: Vec<String>,
}

type NodeFuture<'a> =
    Pin<Box<dyn Future<Output = (String, RuntimeResult<NodeOutcome>)> + Send + 'a>>;

enum RunLoopOutcome {
    Completed(Value),
    Paused(String),
    Cancelled,
}

enum NodeOutcome {
    Completed(Value),
    Failed(String),
}

fn decode_state(value: &Value) -> RunState {
    serde_json::from_value(value.clone()).unwrap_or_default()
}

fn encode_state(state: &RunState) -> RuntimeResult<Value> {
    serde_json::to_value(state).map_err(|e| WorkflowRuntimeError::Storage(e.to_string()))
}

#[derive(Clone)]
struct EvalContext {
    tenant_id: Uuid,
    user_id: Option<Uuid>,
    run_id: Uuid,
    workflow_id: String,
    node_id: String,
    input: Value,
    run_input: Value,
    variables: HashMap<String, Value>,
    completed: HashMap<String, Value>,
}

fn resolve_path<'a>(expr: &str, ctx: &'a EvalContext) -> Option<&'a Value> {
    let expr = expr.trim();
    if expr == "input" {
        return Some(&ctx.input);
    }
    if let Some(rest) = expr.strip_prefix("input.") {
        return navigate(&ctx.input, rest);
    }
    if expr == "run.input" {
        return Some(&ctx.run_input);
    }
    if let Some(rest) = expr.strip_prefix("run.input.") {
        return navigate(&ctx.run_input, rest);
    }
    if expr == "variables" {
        return None;
    }
    if let Some(rest) = expr.strip_prefix("variables.") {
        let mut parts = rest.split('.');
        let first = parts.next()?;
        let mut current = ctx.variables.get(first)?;
        for part in parts {
            current = navigate(current, part)?;
        }
        return Some(current);
    }
    if let Some(rest) = expr.strip_prefix("nodes.") {
        let mut parts = rest.splitn(2, '.');
        let node = parts.next()?;
        let output = ctx.completed.get(node)?;
        return match parts.next() {
            Some(path) => navigate(output, path),
            None => Some(output),
        };
    }
    None
}

fn navigate<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for part in path.split('.') {
        if part.is_empty() {
            continue;
        }
        current = match current {
            Value::Object(map) => map.get(part)?,
            Value::Array(list) => list.get(part.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

fn render_value(value: &Value, ctx: &EvalContext) -> Result<Value, String> {
    match value {
        Value::String(s) => render_string_value(s, ctx),
        Value::Array(items) => Ok(Value::Array(
            items
                .iter()
                .map(|item| render_value(item, ctx))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, value) in map {
                out.insert(key.clone(), render_value(value, ctx)?);
            }
            Ok(Value::Object(out))
        }
        other => Ok(other.clone()),
    }
}

fn render_string_value(template: &str, ctx: &EvalContext) -> Result<Value, String> {
    let trimmed = template.trim();
    if trimmed.starts_with("{{")
        && trimmed.ends_with("}}")
        && trimmed.matches("{{").count() == 1
        && trimmed.matches("}}").count() == 1
    {
        let expr = trimmed[2..trimmed.len() - 2].trim();
        return Ok(resolve_expression_value(expr, ctx).unwrap_or(Value::Null));
    }
    let rendered = render_template_string(template, ctx)?;
    if (rendered.starts_with('{') || rendered.starts_with('['))
        && let Ok(value) = serde_json::from_str::<Value>(&rendered)
    {
        return Ok(value);
    }
    Ok(Value::String(rendered))
}

fn resolve_expression_value(expr: &str, ctx: &EvalContext) -> Option<Value> {
    let expr = expr.trim();
    if expr.starts_with("secrets.") || expr == "secrets" {
        return None;
    }
    match expr {
        "run.id" | "run_id" => Some(Value::String(ctx.run_id.to_string())),
        "tenant.id" | "tenant_id" => Some(Value::String(ctx.tenant_id.to_string())),
        "workflow.id" | "workflow_id" => Some(Value::String(ctx.workflow_id.clone())),
        "node.id" | "node_id" => Some(Value::String(ctx.node_id.clone())),
        "user.id" | "user_id" => ctx.user_id.map(|id| Value::String(id.to_string())),
        _ => resolve_path(expr, ctx).cloned(),
    }
}

fn render_template_string(template: &str, ctx: &EvalContext) -> Result<String, String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find("}}") else {
            return Err("unterminated template expression".to_string());
        };
        let expr = after[..end].trim();
        if let Some(value) = resolve_expression_value(expr, ctx) {
            out.push_str(&value_to_text(&value));
        }
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn eval_rhai(script: &str, ctx: &EvalContext) -> Result<Value, String> {
    let mut engine = rhai::Engine::new();
    engine.set_max_expr_depths(64, 32);
    engine.set_max_operations(200_000);
    engine.set_max_string_size(1_000_000);
    engine.set_max_array_size(10_000);
    engine.set_max_map_size(10_000);
    let mut scope = rhai::Scope::new();
    let input = rhai::serde::to_dynamic(ctx.input.clone())
        .map_err(|e| format!("script input conversion failed: {e}"))?;
    scope.push_dynamic("input", input);
    let vars = rhai::serde::to_dynamic(ctx.variables.clone())
        .map_err(|e| format!("script variables conversion failed: {e}"))?;
    scope.push_dynamic("variables", vars);
    let nodes = rhai::serde::to_dynamic(ctx.completed.clone())
        .map_err(|e| format!("script nodes conversion failed: {e}"))?;
    scope.push_dynamic("nodes", nodes);
    scope.push_dynamic("run_id", rhai::Dynamic::from(ctx.run_id.to_string()));
    scope.push_dynamic("tenant_id", rhai::Dynamic::from(ctx.tenant_id.to_string()));
    scope.push_dynamic("workflow_id", rhai::Dynamic::from(ctx.workflow_id.clone()));
    scope.push_dynamic("node_id", rhai::Dynamic::from(ctx.node_id.clone()));
    let result = engine
        .eval_with_scope::<rhai::Dynamic>(&mut scope, script)
        .map_err(|e| format!("script evaluation failed: {e}"))?;
    if result.is_unit() {
        return Ok(Value::Null);
    }
    let converted: Value = rhai::serde::from_dynamic(&result)
        .map_err(|e| format!("script result conversion failed: {e}"))?;
    Ok(converted)
}

fn eval_condition(condition: &ConditionDef, ctx: &EvalContext) -> Result<bool, String> {
    match condition {
        ConditionDef::Expression { expr } => eval_condition_expr(expr, ctx),
        ConditionDef::Value {
            field,
            operator,
            value,
        } => {
            let actual = resolve_field(field, ctx);
            Ok(compare_values(actual, operator, value))
        }
    }
}

fn resolve_field<'a>(field: &str, ctx: &'a EvalContext) -> Option<&'a Value> {
    if field.trim() == "input" || field.trim().starts_with("input.") {
        return resolve_path(field, ctx);
    }
    if let Some(value) = resolve_path(field, ctx) {
        return Some(value);
    }
    navigate(&ctx.input, field.trim())
}

fn eval_condition_expr(expr: &str, ctx: &EvalContext) -> Result<bool, String> {
    let mut engine = rhai::Engine::new();
    engine.set_max_expr_depths(64, 32);
    engine.set_max_operations(200_000);
    let mut scope = rhai::Scope::new();
    let input = rhai::serde::to_dynamic(ctx.input.clone())
        .map_err(|e| format!("condition input conversion failed: {e}"))?;
    scope.push_dynamic("input", input);
    let vars = rhai::serde::to_dynamic(ctx.variables.clone())
        .map_err(|e| format!("condition variables conversion failed: {e}"))?;
    scope.push_dynamic("variables", vars);
    let nodes = rhai::serde::to_dynamic(ctx.completed.clone())
        .map_err(|e| format!("condition nodes conversion failed: {e}"))?;
    scope.push_dynamic("nodes", nodes);
    let result = engine
        .eval_with_scope::<rhai::Dynamic>(&mut scope, expr)
        .map_err(|e| format!("condition evaluation failed: {e}"))?;
    if let Some(value) = result.clone().try_cast::<bool>() {
        return Ok(value);
    }
    if let Some(value) = result.clone().try_cast::<String>() {
        return match value.as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err("condition did not return a boolean".to_string()),
        };
    }
    if let Some(value) = result.clone().try_cast::<i64>() {
        return Ok(value != 0);
    }
    Err("condition did not return a boolean".to_string())
}

fn compare_values(actual: Option<&Value>, operator: &str, expected: &Value) -> bool {
    let op = operator.trim().to_ascii_lowercase();
    match op.as_str() {
        "exists" => actual.is_some(),
        "not_exists" | "missing" => actual.is_none(),
        "is_null" | "null" => actual.map(|v| v.is_null()).unwrap_or(true),
        "not_null" => actual.map(|v| !v.is_null()).unwrap_or(false),
        _ => {
            let Some(actual) = actual else {
                return matches!(op.as_str(), "ne" | "!=" | "not_eq");
            };
            match op.as_str() {
                "eq" | "==" | "equals" => values_equal(actual, expected),
                "ne" | "!=" | "not_eq" => !values_equal(actual, expected),
                "gt" | ">" => compare_order(actual, expected)
                    .map(|o| o.is_gt())
                    .unwrap_or(false),
                "gte" | ">=" => compare_order(actual, expected)
                    .map(|o| o.is_ge())
                    .unwrap_or(false),
                "lt" | "<" => compare_order(actual, expected)
                    .map(|o| o.is_lt())
                    .unwrap_or(false),
                "lte" | "<=" => compare_order(actual, expected)
                    .map(|o| o.is_le())
                    .unwrap_or(false),
                "contains" => match actual {
                    Value::String(s) => expected.as_str().map(|e| s.contains(e)).unwrap_or(false),
                    Value::Array(items) => items.iter().any(|v| values_equal(v, expected)),
                    Value::Object(map) => expected
                        .as_str()
                        .map(|key| map.contains_key(key))
                        .unwrap_or(false),
                    _ => false,
                },
                "in" => match expected {
                    Value::Array(items) => items.iter().any(|v| values_equal(actual, v)),
                    Value::Object(map) => actual
                        .as_str()
                        .map(|key| map.contains_key(key))
                        .unwrap_or(false),
                    Value::String(s) => actual
                        .as_str()
                        .map(|needle| s.contains(needle))
                        .unwrap_or(false),
                    _ => false,
                },
                "starts_with" => actual
                    .as_str()
                    .zip(expected.as_str())
                    .map(|(a, b)| a.starts_with(b))
                    .unwrap_or(false),
                "ends_with" => actual
                    .as_str()
                    .zip(expected.as_str())
                    .map(|(a, b)| a.ends_with(b))
                    .unwrap_or(false),
                "regex" | "matches" => {
                    let Some(text) = actual.as_str() else {
                        return false;
                    };
                    let Some(pattern) = expected.as_str() else {
                        return false;
                    };
                    Regex::new(pattern)
                        .map(|re| re.is_match(text))
                        .unwrap_or(false)
                }
                _ => false,
            }
        }
    }
}

fn values_equal(a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return (x - y).abs() < f64::EPSILON;
    }
    false
}

fn compare_order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Some(x), Some(y)) = (a.as_f64(), b.as_f64()) {
        return x.partial_cmp(&y);
    }
    match (a.as_str(), b.as_str()) {
        (Some(x), Some(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

fn eval_transform(transform: &TransformDef, ctx: &EvalContext) -> Result<Value, String> {
    match transform {
        TransformDef::Template { template } => render_string_value(template, ctx),
        TransformDef::Expression { expr } => eval_rhai(expr, ctx),
        TransformDef::MapReduce { map, reduce } => {
            let items = ctx
                .input
                .as_array()
                .cloned()
                .or_else(|| ctx.input.get("items").and_then(|v| v.as_array()).cloned())
                .ok_or_else(|| "map_reduce transform expects an array input".to_string())?;
            let mut mapped = Vec::with_capacity(items.len());
            for item in items {
                let mut item_ctx = ctx.clone();
                item_ctx.input = item;
                let value = match map {
                    Some(expr) if !expr.trim().is_empty() => eval_rhai(expr, &item_ctx)?,
                    _ => item_ctx.input.clone(),
                };
                mapped.push(value);
            }
            if let Some(reduce_expr) = reduce.as_deref().filter(|e| !e.trim().is_empty()) {
                let mut reduce_ctx = ctx.clone();
                reduce_ctx.input = Value::Array(mapped);
                eval_rhai(reduce_expr, &reduce_ctx)
            } else {
                Ok(Value::Array(mapped))
            }
        }
    }
}

/// Validate a workflow definition and return its normalized version string.
pub fn validate_workflow_definition(definition: &WorkflowDefinition) -> RuntimeResult<String> {
    validate_definition(definition)?;
    Ok(definition_version(definition))
}

/// Load and parse a DSL definition encoded as YAML, TOML or JSON.
pub fn parse_definition_document(
    body: &str,
    format: Option<&str>,
) -> RuntimeResult<WorkflowDefinition> {
    let normalized = format.map(|f| f.trim().to_ascii_lowercase());
    let definition = match normalized.as_deref() {
        Some("yaml") | Some("yml") => serde_yaml::from_str(body)
            .map_err(|e| WorkflowRuntimeError::InvalidInput(format!("invalid YAML: {e}")))?,
        Some("toml") => toml::from_str(body)
            .map_err(|e| WorkflowRuntimeError::InvalidInput(format!("invalid TOML: {e}")))?,
        Some("json") => serde_json::from_str(body)
            .map_err(|e| WorkflowRuntimeError::InvalidInput(format!("invalid JSON: {e}")))?,
        Some(other) => {
            return Err(WorkflowRuntimeError::InvalidInput(format!(
                "unsupported workflow definition format '{other}'"
            )));
        }
        None => {
            if let Ok(def) = serde_json::from_str::<WorkflowDefinition>(body) {
                def
            } else if let Ok(def) = serde_yaml::from_str::<WorkflowDefinition>(body) {
                def
            } else {
                toml::from_str::<WorkflowDefinition>(body).map_err(|e| {
                    WorkflowRuntimeError::InvalidInput(format!(
                        "could not parse workflow definition as JSON, YAML or TOML: {e}"
                    ))
                })?
            }
        }
    };
    validate_definition(&definition)?;
    info!(workflow_id = %definition.metadata.id, "parsed workflow definition");
    Ok(definition)
}
