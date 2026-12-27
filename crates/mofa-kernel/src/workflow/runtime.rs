//! Durable business workflow runtime contracts.
//!
//! The kernel layer defines only the data types, errors and storage trait for
//! restartable workflow executions. Concrete stores and the execution engine
//! live in `mofa-foundation`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// Errors returned by durable workflow services and stores.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum WorkflowRuntimeError {
    /// Requested workflow definition, run or node does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// Input or workflow definition failed validation.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Workflow definition is structurally invalid.
    #[error("workflow validation failed: {0}")]
    Validation(String),
    /// Conflicting state transition or duplicate resource.
    #[error("conflict: {0}")]
    Conflict(String),
    /// A node or workflow execution failed.
    #[error("execution failed: {0}")]
    Execution(String),
    /// A feature required by the node is not available.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Persistence backend failure.
    #[error("storage error: {0}")]
    Storage(String),
}

/// Result alias for durable workflow operations.
pub type WorkflowRuntimeResult<T> = Result<T, WorkflowRuntimeError>;

/// Lifecycle status of a workflow run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum WorkflowRunStatus {
    /// Created but not started yet.
    Pending,
    /// Currently executing nodes.
    Running,
    /// Paused on a Wait node and waiting for external input.
    Paused,
    /// Finished successfully.
    Completed,
    /// Finished with an unrecoverable error.
    Failed,
    /// Cancelled before completion.
    Cancelled,
}

impl WorkflowRunStatus {
    /// Whether the run can no longer transition to another state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }

    /// Stable database/API string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parse from its stable string representation.
    pub fn parse(value: &str) -> WorkflowRuntimeResult<Self> {
        match value {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            other => Err(WorkflowRuntimeError::Storage(format!(
                "unknown workflow run status: {other}"
            ))),
        }
    }
}

/// Lifecycle status of one node execution within a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum NodeRunStatus {
    /// Node is executing.
    Running,
    /// Node completed and its output is checkpointed.
    Completed,
    /// Node failed after exhausting retries.
    Failed,
    /// Node is a Wait node paused for external input.
    Waiting,
    /// Node was cancelled with its run.
    Cancelled,
    /// Node was intentionally not executed.
    Skipped,
}

impl NodeRunStatus {
    /// Whether the node has reached a terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Skipped
        )
    }

    /// Stable database/API string representation.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Waiting => "waiting",
            Self::Cancelled => "cancelled",
            Self::Skipped => "skipped",
        }
    }

    /// Parse from its stable string representation.
    pub fn parse(value: &str) -> WorkflowRuntimeResult<Self> {
        match value {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "waiting" => Ok(Self::Waiting),
            "cancelled" => Ok(Self::Cancelled),
            "skipped" => Ok(Self::Skipped),
            other => Err(WorkflowRuntimeError::Storage(format!(
                "unknown node run status: {other}"
            ))),
        }
    }
}

/// Versioned workflow definition stored on behalf of a tenant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefinitionRecord {
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Workflow identifier from `metadata.id`.
    pub workflow_id: String,
    /// Version string; defaults to `"1"` when not supplied.
    pub version: String,
    /// Human-readable name.
    pub name: String,
    /// Optional description.
    pub description: String,
    /// Serialized `WorkflowDefinition` JSON.
    pub definition: Value,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Lightweight summary of one stored workflow definition version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowVersionInfo {
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Workflow identifier.
    pub workflow_id: String,
    /// Version string.
    pub version: String,
    /// Human-readable name.
    pub name: String,
    /// Optional description.
    pub description: String,
    /// Whether this version is the active version for new runs.
    pub active: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl WorkflowVersionInfo {
    /// Build a summary from a definition record.
    pub fn from_record(record: &WorkflowDefinitionRecord, active: bool) -> Self {
        Self {
            tenant_id: record.tenant_id,
            workflow_id: record.workflow_id.clone(),
            version: record.version.clone(),
            name: record.name.clone(),
            description: record.description.clone(),
            active,
            created_at: record.created_at,
            updated_at: record.updated_at,
        }
    }
}

/// One durable execution of a workflow definition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowRun {
    /// Unique run identifier.
    pub id: Uuid,
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Referenced workflow identifier.
    pub workflow_id: String,
    /// Resolved definition version used for this run.
    pub workflow_version: String,
    /// Current lifecycle status.
    pub status: WorkflowRunStatus,
    /// Original run input.
    pub input: Value,
    /// Final workflow output when completed.
    pub output: Option<Value>,
    /// Node currently executing or paused.
    pub current_node_id: Option<String>,
    /// Last execution error, if failed.
    pub error: Option<String>,
    /// Optional caller-supplied idempotency key (unique per tenant).
    pub idempotency_key: Option<String>,
    /// Authenticated user that started the run, if any.
    pub created_by: Option<Uuid>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// First transition to running.
    pub started_at: Option<DateTime<Utc>>,
    /// Terminal timestamp.
    pub completed_at: Option<DateTime<Utc>>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Durable record for one node execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowNodeRun {
    /// Unique node run identifier.
    pub id: Uuid,
    /// Parent workflow run.
    pub run_id: Uuid,
    /// Node identifier from the definition.
    pub node_id: String,
    /// Node kind (`start`, `task`, `condition`, `wait`, ...).
    pub node_type: String,
    /// Execution status.
    pub status: NodeRunStatus,
    /// Number of attempts performed.
    pub attempt: u32,
    /// Input value supplied to the node.
    pub input: Value,
    /// Output value produced by the node.
    pub output: Option<Value>,
    /// Error message when the node failed.
    pub error: Option<String>,
    /// Execution start timestamp.
    pub started_at: DateTime<Utc>,
    /// Completion timestamp.
    pub completed_at: Option<DateTime<Utc>>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Checkpoint persisted after every node transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowCheckpoint {
    /// Parent workflow run.
    pub run_id: Uuid,
    /// Engine state (`nodes`, `variables`, `last_output`, `steps`, ...).
    pub state: Value,
    /// Next node to execute when resuming.
    pub next_node_id: Option<String>,
    /// Wait node currently awaiting external input.
    pub waiting_node_id: Option<String>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Durable event emitted while a workflow run progresses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowEvent {
    /// Unique event identifier.
    pub id: Uuid,
    /// Owning workflow run.
    pub run_id: Uuid,
    /// Monotonically increasing global event sequence.
    pub seq: i64,
    /// Event kind (e.g. `run_started`, `node_completed`, `run_paused`).
    pub event_type: String,
    /// Related node, when applicable.
    pub node_id: Option<String>,
    /// Event payload.
    pub payload: Value,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
}

/// Storage contract for definitions, runs, node runs, checkpoints and events.
#[async_trait]
pub trait WorkflowRuntimeStore: Send + Sync {
    /// Insert or update a workflow definition version.
    async fn save_definition(
        &self,
        definition: &WorkflowDefinitionRecord,
    ) -> WorkflowRuntimeResult<()>;

    /// Fetch a specific definition version.
    async fn get_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
        version: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>>;

    /// Fetch the most recently saved version of a workflow definition.
    async fn latest_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>>;

    /// List all definitions for a tenant, newest first.
    async fn list_definitions(
        &self,
        tenant_id: Uuid,
    ) -> WorkflowRuntimeResult<Vec<WorkflowDefinitionRecord>>;

    /// List all stored versions of one workflow, newest first.
    ///
    /// The default implementation filters [`Self::list_definitions`], so
    /// existing stores keep working without changes.
    async fn list_definition_versions(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Vec<WorkflowDefinitionRecord>> {
        let mut definitions = self.list_definitions(tenant_id).await?;
        definitions.retain(|record| record.workflow_id == workflow_id);
        Ok(definitions)
    }

    /// Fetch the explicitly activated version, falling back to the latest
    /// saved version when no activation has been recorded.
    async fn get_active_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>> {
        self.latest_definition(tenant_id, workflow_id).await
    }

    /// Mark one stored version as active for new runs.
    ///
    /// Stores that do not support explicit activation return
    /// [`WorkflowRuntimeError::Unsupported`].
    async fn set_active_definition(
        &self,
        _tenant_id: Uuid,
        _workflow_id: &str,
        _version: &str,
    ) -> WorkflowRuntimeResult<()> {
        Err(WorkflowRuntimeError::Unsupported(
            "this workflow store does not support explicit version activation".to_string(),
        ))
    }

    /// Persist a new run. Implementations enforce tenant idempotency uniqueness.
    async fn create_run(&self, run: &WorkflowRun) -> WorkflowRuntimeResult<WorkflowRun>;

    /// Find a run by tenant-scoped idempotency key.
    async fn find_run_by_idempotency(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowRun>>;

    /// Update a mutable field set of an existing run.
    async fn update_run(&self, run: &WorkflowRun) -> WorkflowRuntimeResult<()>;

    /// Fetch a run scoped to its tenant.
    async fn get_run(
        &self,
        tenant_id: Uuid,
        run_id: Uuid,
    ) -> WorkflowRuntimeResult<Option<WorkflowRun>>;

    /// Fetch a run by id without tenant scoping (internal worker use).
    async fn get_run_unscoped(&self, run_id: Uuid) -> WorkflowRuntimeResult<Option<WorkflowRun>>;

    /// List runs for a tenant with optional filters.
    async fn list_runs(
        &self,
        tenant_id: Uuid,
        workflow_id: Option<&str>,
        status: Option<WorkflowRunStatus>,
        limit: i64,
    ) -> WorkflowRuntimeResult<Vec<WorkflowRun>>;

    /// List runs across tenants that should be resumed after a restart.
    async fn list_recoverable_runs(&self, limit: i64) -> WorkflowRuntimeResult<Vec<WorkflowRun>>;

    /// Insert or update a node run.
    async fn upsert_node_run(&self, node: &WorkflowNodeRun) -> WorkflowRuntimeResult<()>;

    /// Fetch one node run by `(run_id, node_id)`.
    async fn get_node_run(
        &self,
        run_id: Uuid,
        node_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowNodeRun>>;

    /// List all node runs of a workflow run in execution order.
    async fn list_node_runs(&self, run_id: Uuid) -> WorkflowRuntimeResult<Vec<WorkflowNodeRun>>;

    /// Insert or update the latest checkpoint of a run.
    async fn save_checkpoint(&self, checkpoint: &WorkflowCheckpoint) -> WorkflowRuntimeResult<()>;

    /// Fetch the latest checkpoint of a run.
    async fn get_checkpoint(
        &self,
        run_id: Uuid,
    ) -> WorkflowRuntimeResult<Option<WorkflowCheckpoint>>;

    /// Append an event for a run. The store assigns `id`, `seq` and `created_at`.
    async fn append_event(&self, event: &WorkflowEvent) -> WorkflowRuntimeResult<WorkflowEvent>;

    /// List events for a run after a cursor sequence, oldest first.
    async fn list_events(
        &self,
        run_id: Uuid,
        after_seq: i64,
        limit: i64,
    ) -> WorkflowRuntimeResult<Vec<WorkflowEvent>>;
}
