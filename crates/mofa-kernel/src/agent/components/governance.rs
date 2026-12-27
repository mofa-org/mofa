//! Tool execution context and governance contracts.
//!
//! The microkernel only defines plain data types and traits for tool
//! governance: execution context propagation, permission checks, human
//! approval, idempotent replay, transactional outbox records and
//! compensation handlers. Concrete in-memory or database-backed
//! implementations live in the plugin and foundation layers.

use crate::agent::error::{AgentError, AgentResult};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Execution context propagated through the tool call chain.
///
/// All fields use `#[serde(default)]` so tool inputs persisted before the
/// context was introduced still deserialize cleanly.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolContext {
    /// Tenant owning the tool call.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// End user invoking the tool.
    #[serde(default)]
    pub user_id: Option<String>,
    /// Conversation or API session ID.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Workflow task or job ID.
    #[serde(default)]
    pub task_id: Option<String>,
    /// Agent ID executing the call.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Durable workflow run ID.
    #[serde(default)]
    pub run_id: Option<String>,
    /// Workflow node ID.
    #[serde(default)]
    pub node_id: Option<String>,
    /// Unique tool call ID.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// Permissions granted to this tool call (`*` or `prefix:*` wildcards
    /// supported in addition to exact names).
    #[serde(default)]
    pub permissions: Vec<String>,
    /// Current human approval status.
    #[serde(default)]
    pub approval_status: ToolApprovalStatus,
    /// Idempotency key scoped to the current tool call.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Absolute deadline after which the call must not start and should be
    /// cancelled if still running.
    #[serde(default)]
    pub deadline: Option<DateTime<Utc>>,
    /// Cooperative cancellation token. Not serialized.
    #[serde(skip)]
    pub cancellation_token: CancellationToken,
    /// Arbitrary business metadata (variables, outbox topic, etc.).
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
}

impl ToolContext {
    /// Create an empty context.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the tenant ID.
    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Set the user ID.
    pub fn with_user(mut self, user_id: impl Into<String>) -> Self {
        self.user_id = Some(user_id.into());
        self
    }

    /// Set the session ID.
    pub fn with_session(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Set the task ID.
    pub fn with_task(mut self, task_id: impl Into<String>) -> Self {
        self.task_id = Some(task_id.into());
        self
    }

    /// Set the agent ID.
    pub fn with_agent(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    /// Set the workflow run ID.
    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    /// Set the workflow node ID.
    pub fn with_node(mut self, node_id: impl Into<String>) -> Self {
        self.node_id = Some(node_id.into());
        self
    }

    /// Set the tool call ID.
    pub fn with_tool_call(mut self, tool_call_id: impl Into<String>) -> Self {
        self.tool_call_id = Some(tool_call_id.into());
        self
    }

    /// Grant one permission.
    pub fn with_permission(mut self, permission: impl Into<String>) -> Self {
        self.permissions.push(permission.into());
        self
    }

    /// Grant multiple permissions.
    pub fn with_permissions<I, S>(mut self, permissions: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.permissions
            .extend(permissions.into_iter().map(Into::into));
        self
    }

    /// Set the approval status.
    pub fn with_approval_status(mut self, status: ToolApprovalStatus) -> Self {
        self.approval_status = status;
        self
    }

    /// Set the idempotency key.
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// Set an absolute deadline.
    pub fn with_deadline(mut self, deadline: DateTime<Utc>) -> Self {
        self.deadline = Some(deadline);
        self
    }

    /// Set a relative deadline from now.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        let chrono_timeout = ChronoDuration::from_std(timeout)
            .unwrap_or_else(|_| ChronoDuration::seconds(i64::MAX / 1000));
        self.deadline = Some(Utc::now() + chrono_timeout);
        self
    }

    /// Set the cancellation token.
    pub fn with_cancellation_token(mut self, token: CancellationToken) -> Self {
        self.cancellation_token = token;
        self
    }

    /// Add one metadata entry.
    pub fn with_metadata(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }

    /// Return a copy scoped to a specific tool call ID.
    pub fn for_tool_call(&self, tool_call_id: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        cloned.tool_call_id = Some(tool_call_id.into());
        cloned
    }

    /// Get a string metadata value.
    pub fn metadata_str(&self, key: &str) -> Option<&str> {
        self.metadata.get(key).and_then(|value| value.as_str())
    }

    /// Check whether this context grants `permission`.
    ///
    /// Exact matches, wildcard `*`, and namespace wildcards such as
    /// `data:*` matching `data:write` are supported.
    pub fn has_permission(&self, permission: &str) -> bool {
        self.permissions.iter().any(|granted| {
            granted == "*"
                || granted == permission
                || granted.strip_suffix(":*").is_some_and(|prefix| {
                    permission.starts_with(prefix)
                        && permission.len() > prefix.len()
                        && permission.as_bytes()[prefix.len()] == b':'
                })
        })
    }

    /// Verify a single permission.
    pub fn check_permission(&self, permission: &str) -> AgentResult<()> {
        if self.has_permission(permission) {
            Ok(())
        } else {
            Err(AgentError::PermissionDenied(format!(
                "missing required permission '{}'",
                permission
            )))
        }
    }

    /// Verify a set of required permissions.
    pub fn check_permissions<S: AsRef<str>>(&self, required: &[S]) -> AgentResult<()> {
        for permission in required {
            self.check_permission(permission.as_ref())?;
        }
        Ok(())
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation_token.is_cancelled()
    }

    /// Whether the operation deadline has passed.
    pub fn is_expired(&self) -> bool {
        self.deadline
            .map(|deadline| Utc::now() >= deadline)
            .unwrap_or(false)
    }

    /// Remaining time before the deadline, if one is configured.
    pub fn remaining_time(&self) -> Option<Duration> {
        self.deadline.map(|deadline| {
            let remaining = deadline - Utc::now();
            remaining
                .to_std()
                .unwrap_or_else(|_| Duration::from_millis(0))
        })
    }

    /// Verify the call is neither cancelled nor past its deadline.
    pub fn check_active(&self) -> AgentResult<()> {
        if self.is_cancelled() {
            return Err(AgentError::Interrupted);
        }
        if self.is_expired() {
            return Err(AgentError::Timeout { duration_ms: 0 });
        }
        Ok(())
    }
}

/// Human approval status carried with a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolApprovalStatus {
    /// The tool does not require approval.
    #[default]
    NotRequired,
    /// Approval has been requested and is pending.
    Pending,
    /// Approval was granted.
    Approved,
    /// Approval was rejected.
    Rejected,
}

/// Human approval request for a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolApprovalRequest {
    /// Execution context of the call.
    pub context: ToolContext,
    /// Tool name.
    pub tool_name: String,
    /// Tool arguments.
    pub arguments: Value,
}

impl ToolApprovalRequest {
    /// Create a new approval request.
    pub fn new(context: ToolContext, tool_name: impl Into<String>, arguments: Value) -> Self {
        Self {
            context,
            tool_name: tool_name.into(),
            arguments,
        }
    }
}

/// Decision returned by a human approval provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
#[non_exhaustive]
pub enum ToolApprovalDecision {
    /// The call may proceed.
    Approved {
        /// Optional reviewer comment.
        #[serde(default)]
        comment: Option<String>,
    },
    /// The call must not proceed.
    Rejected {
        /// Reason for rejection.
        reason: String,
    },
}

impl ToolApprovalDecision {
    /// Build an approval decision.
    pub fn approved(comment: Option<String>) -> Self {
        Self::Approved { comment }
    }

    /// Build a rejection decision.
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self::Rejected {
            reason: reason.into(),
        }
    }

    /// Whether the decision allows execution.
    pub fn is_approved(&self) -> bool {
        matches!(self, Self::Approved { .. })
    }
}

/// Provider that obtains human approval for sensitive tool calls.
#[async_trait]
pub trait ToolApprovalProvider: Send + Sync {
    /// Request approval and wait until a decision is available.
    async fn request_approval(
        &self,
        request: &ToolApprovalRequest,
    ) -> AgentResult<ToolApprovalDecision>;
}

/// Lifecycle status of an idempotency record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IdempotencyStatus {
    /// The call is currently executing.
    #[default]
    InProgress,
    /// The call completed and its result is stored.
    Completed,
    /// The call failed.
    Failed,
}

/// Stored idempotency state for a tool call.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencyRecord {
    /// Namespaced idempotency key.
    pub key: String,
    /// Tool name.
    pub tool_name: String,
    /// Record status.
    pub status: IdempotencyStatus,
    /// Optional tenant ID.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Stored result for completed calls.
    #[serde(default)]
    pub result: Option<Value>,
    /// Error message for failed calls.
    #[serde(default)]
    pub error: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

impl IdempotencyRecord {
    /// Create a new in-progress record.
    pub fn in_progress(
        key: impl Into<String>,
        tool_name: impl Into<String>,
        tenant_id: Option<String>,
    ) -> Self {
        let now = Utc::now();
        Self {
            key: key.into(),
            tool_name: tool_name.into(),
            status: IdempotencyStatus::InProgress,
            tenant_id,
            result: None,
            error: None,
            created_at: now,
            updated_at: now,
        }
    }
}

/// Result of attempting to acquire an idempotency key.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum IdempotencyAcquire {
    /// The caller owns the key and should execute the operation.
    Acquired,
    /// The operation already completed; replay the cached result.
    Completed(Value),
    /// Another call with the same key is still running.
    InProgress,
}

/// Persistence contract for idempotent tool execution.
#[async_trait]
pub trait ToolIdempotencyStore: Send + Sync {
    /// Fetch a record by namespaced key.
    async fn get(&self, key: &str) -> AgentResult<Option<IdempotencyRecord>>;

    /// Attempt to acquire an idempotency key.
    async fn try_acquire(
        &self,
        key: &str,
        tool_name: &str,
        tenant_id: Option<&str>,
    ) -> AgentResult<IdempotencyAcquire>;

    /// Store a successful result.
    async fn complete(&self, key: &str, result: &Value) -> AgentResult<()>;

    /// Record a failure so the key can be retried.
    async fn fail(&self, key: &str, error: &str) -> AgentResult<()>;
}

/// Status of an outbox entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum OutboxStatus {
    /// Waiting to be published.
    #[default]
    Pending,
    /// Successfully published.
    Published,
    /// Publishing failed.
    Failed,
}

/// Transactional outbox record for side effects triggered by tool calls.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxEntry {
    /// Unique entry ID.
    pub id: String,
    /// Owning tenant.
    #[serde(default)]
    pub tenant_id: Option<String>,
    /// Destination topic / channel.
    pub topic: String,
    /// Event payload.
    pub payload: Value,
    /// Delivery status.
    pub status: OutboxStatus,
    /// Delivery attempts.
    #[serde(default)]
    pub attempts: u32,
    /// Last delivery error.
    #[serde(default)]
    pub last_error: Option<String>,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Publication timestamp.
    #[serde(default)]
    pub published_at: Option<DateTime<Utc>>,
    /// Extra metadata.
    #[serde(default)]
    pub metadata: HashMap<String, Value>,
}

impl OutboxEntry {
    /// Create a pending outbox entry.
    pub fn new(topic: impl Into<String>, payload: Value) -> Self {
        Self {
            id: Uuid::now_v7().to_string(),
            tenant_id: None,
            topic: topic.into(),
            payload,
            status: OutboxStatus::Pending,
            attempts: 0,
            last_error: None,
            created_at: Utc::now(),
            published_at: None,
            metadata: HashMap::new(),
        }
    }

    /// Attach a tenant ID.
    pub fn with_tenant(mut self, tenant_id: impl Into<String>) -> Self {
        self.tenant_id = Some(tenant_id.into());
        self
    }

    /// Attach metadata.
    pub fn with_metadata(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }
}

/// Persistence contract for the transactional outbox.
#[async_trait]
pub trait OutboxStore: Send + Sync {
    /// Persist a new outbox entry.
    async fn enqueue(&self, entry: OutboxEntry) -> AgentResult<()>;

    /// List pending entries up to `limit`.
    async fn list_pending(&self, limit: usize) -> AgentResult<Vec<OutboxEntry>>;

    /// Mark an entry as published.
    async fn mark_published(&self, id: &str) -> AgentResult<()>;

    /// Mark an entry as failed.
    async fn mark_failed(&self, id: &str, error: &str) -> AgentResult<()>;
}

/// Handler invoked to compensate a failed or rolled-back tool call.
#[async_trait]
pub trait CompensationHandler: Send + Sync {
    /// Run compensation logic for a tool execution.
    async fn compensate(&self, ctx: &ToolContext, input: &Value, output: &Value)
    -> AgentResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_context_serde_defaults_and_roundtrip() {
        let legacy: ToolContext = serde_json::from_value(json!({"tenant_id": "t1"})).unwrap();
        assert_eq!(legacy.tenant_id.as_deref(), Some("t1"));
        assert!(legacy.permissions.is_empty());
        assert_eq!(legacy.approval_status, ToolApprovalStatus::NotRequired);
        assert!(legacy.deadline.is_none());

        let ctx = ToolContext::new()
            .with_tenant("t1")
            .with_user("u1")
            .with_permissions(["data:*", "workflow:run"])
            .with_metadata("trace", json!("abc"))
            .with_tool_call("call-1");
        let value = serde_json::to_value(&ctx).unwrap();
        let decoded: ToolContext = serde_json::from_value(value).unwrap();
        assert_eq!(decoded.user_id.as_deref(), Some("u1"));
        assert_eq!(decoded.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(decoded.metadata_str("trace"), Some("abc"));
    }

    #[test]
    fn permissions_support_exact_and_wildcards() {
        let ctx = ToolContext::new().with_permissions(["data:*", "workflow:read"]);
        assert!(ctx.has_permission("data:read"));
        assert!(ctx.has_permission("data:write"));
        assert!(ctx.has_permission("workflow:read"));
        assert!(!ctx.has_permission("workflow:run"));
        assert!(ctx.check_permission("data:read").is_ok());
        assert!(matches!(
            ctx.check_permission("workflow:run"),
            Err(AgentError::PermissionDenied(_))
        ));

        let all = ToolContext::new().with_permission("*");
        assert!(all.has_permission("anything"));
        assert!(!ToolContext::new().has_permission("data:read"));
    }

    #[test]
    fn deadline_and_cancellation_checks() {
        let ctx = ToolContext::new().with_timeout(Duration::from_secs(60));
        assert!(!ctx.is_expired());
        assert!(ctx.remaining_time().is_some());
        assert!(ctx.check_active().is_ok());

        let expired = ToolContext::new().with_timeout(Duration::from_millis(0));
        assert!(expired.is_expired());
        assert!(matches!(
            expired.check_active(),
            Err(AgentError::Timeout { .. })
        ));

        let token = CancellationToken::new();
        let cancelled = ToolContext::new().with_cancellation_token(token.clone());
        token.cancel();
        assert!(cancelled.is_cancelled());
        assert!(matches!(
            cancelled.check_active(),
            Err(AgentError::Interrupted)
        ));
    }
}
