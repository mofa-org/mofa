//! Tool execution governance.
//!
//! Provides an in-memory idempotency store, an in-memory transactional
//! outbox, and a [`ToolGovernor`] that enforces permissions, human approval,
//! deadlines/cancellation, idempotent replay, outbox emission and
//! compensation around tool execution.
//!
//! The contracts live in `mofa-kernel`; this module contains the concrete
//! in-memory implementation shared by plugins and the SDK.

use crate::{PluginError, PluginResult};
use mofa_kernel::agent::components::governance::{
    CompensationHandler, IdempotencyAcquire, IdempotencyRecord, IdempotencyStatus, OutboxEntry,
    OutboxStatus, OutboxStore, ToolApprovalDecision, ToolApprovalProvider, ToolApprovalRequest,
    ToolApprovalStatus, ToolContext, ToolIdempotencyStore,
};
use mofa_kernel::agent::error::AgentError;
use parking_lot::{Mutex, RwLock};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// In-memory implementation of [`ToolIdempotencyStore`].
#[derive(Default)]
pub struct InMemoryIdempotencyStore {
    records: Mutex<HashMap<String, IdempotencyRecord>>,
}

impl InMemoryIdempotencyStore {
    /// Create an empty store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of tracked idempotency keys.
    pub fn len(&self) -> usize {
        self.records.lock().len()
    }

    /// Whether the store has no records.
    pub fn is_empty(&self) -> bool {
        self.records.lock().is_empty()
    }

    /// Snapshot all records (useful for diagnostics and tests).
    pub fn snapshot(&self) -> Vec<IdempotencyRecord> {
        self.records.lock().values().cloned().collect()
    }
}

#[async_trait::async_trait]
impl ToolIdempotencyStore for InMemoryIdempotencyStore {
    async fn get(
        &self,
        key: &str,
    ) -> mofa_kernel::agent::error::AgentResult<Option<IdempotencyRecord>> {
        Ok(self.records.lock().get(key).cloned())
    }

    async fn try_acquire(
        &self,
        key: &str,
        tool_name: &str,
        tenant_id: Option<&str>,
    ) -> mofa_kernel::agent::error::AgentResult<IdempotencyAcquire> {
        let mut records = self.records.lock();
        match records.get(key).map(|record| record.status) {
            Some(IdempotencyStatus::Completed) => {
                let result = records
                    .get(key)
                    .and_then(|record| record.result.clone())
                    .unwrap_or(Value::Null);
                Ok(IdempotencyAcquire::Completed(result))
            }
            Some(IdempotencyStatus::InProgress) => Ok(IdempotencyAcquire::InProgress),
            Some(IdempotencyStatus::Failed) | None => {
                records.insert(
                    key.to_string(),
                    IdempotencyRecord::in_progress(
                        key,
                        tool_name,
                        tenant_id.map(ToOwned::to_owned),
                    ),
                );
                Ok(IdempotencyAcquire::Acquired)
            }
            _ => {
                records.insert(
                    key.to_string(),
                    IdempotencyRecord::in_progress(
                        key,
                        tool_name,
                        tenant_id.map(ToOwned::to_owned),
                    ),
                );
                Ok(IdempotencyAcquire::Acquired)
            }
        }
    }

    async fn complete(
        &self,
        key: &str,
        result: &Value,
    ) -> mofa_kernel::agent::error::AgentResult<()> {
        let mut records = self.records.lock();
        let now = chrono::Utc::now();
        if let Some(record) = records.get_mut(key) {
            record.status = IdempotencyStatus::Completed;
            record.result = Some(result.clone());
            record.error = None;
            record.updated_at = now;
        } else {
            records.insert(
                key.to_string(),
                IdempotencyRecord {
                    key: key.to_string(),
                    tool_name: String::new(),
                    status: IdempotencyStatus::Completed,
                    tenant_id: None,
                    result: Some(result.clone()),
                    error: None,
                    created_at: now,
                    updated_at: now,
                },
            );
        }
        Ok(())
    }

    async fn fail(&self, key: &str, error: &str) -> mofa_kernel::agent::error::AgentResult<()> {
        let mut records = self.records.lock();
        let now = chrono::Utc::now();
        if let Some(record) = records.get_mut(key) {
            record.status = IdempotencyStatus::Failed;
            record.result = None;
            record.error = Some(error.to_string());
            record.updated_at = now;
        } else {
            records.insert(
                key.to_string(),
                IdempotencyRecord {
                    key: key.to_string(),
                    tool_name: String::new(),
                    status: IdempotencyStatus::Failed,
                    tenant_id: None,
                    result: None,
                    error: Some(error.to_string()),
                    created_at: now,
                    updated_at: now,
                },
            );
        }
        Ok(())
    }
}

/// In-memory implementation of [`OutboxStore`].
#[derive(Default)]
pub struct InMemoryOutboxStore {
    entries: Mutex<Vec<OutboxEntry>>,
}

impl InMemoryOutboxStore {
    /// Create an empty outbox.
    pub fn new() -> Self {
        Self::default()
    }

    /// Snapshot all entries (useful for diagnostics and tests).
    pub fn snapshot(&self) -> Vec<OutboxEntry> {
        self.entries.lock().clone()
    }

    /// Number of pending entries.
    pub fn pending_count(&self) -> usize {
        self.entries
            .lock()
            .iter()
            .filter(|entry| entry.status == OutboxStatus::Pending)
            .count()
    }
}

#[async_trait::async_trait]
impl OutboxStore for InMemoryOutboxStore {
    async fn enqueue(&self, entry: OutboxEntry) -> mofa_kernel::agent::error::AgentResult<()> {
        self.entries.lock().push(entry);
        Ok(())
    }

    async fn list_pending(
        &self,
        limit: usize,
    ) -> mofa_kernel::agent::error::AgentResult<Vec<OutboxEntry>> {
        Ok(self
            .entries
            .lock()
            .iter()
            .filter(|entry| entry.status == OutboxStatus::Pending)
            .take(limit)
            .cloned()
            .collect())
    }

    async fn mark_published(&self, id: &str) -> mofa_kernel::agent::error::AgentResult<()> {
        let mut entries = self.entries.lock();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or_else(|| AgentError::NotFound(format!("outbox entry '{}'", id)))?;
        entry.status = OutboxStatus::Published;
        entry.published_at = Some(chrono::Utc::now());
        entry.attempts = entry.attempts.saturating_add(1);
        entry.last_error = None;
        Ok(())
    }

    async fn mark_failed(
        &self,
        id: &str,
        error: &str,
    ) -> mofa_kernel::agent::error::AgentResult<()> {
        let mut entries = self.entries.lock();
        let entry = entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or_else(|| AgentError::NotFound(format!("outbox entry '{}'", id)))?;
        entry.status = OutboxStatus::Failed;
        entry.attempts = entry.attempts.saturating_add(1);
        entry.last_error = Some(error.to_string());
        Ok(())
    }
}

/// Configuration for [`ToolGovernor`].
#[derive(Debug, Clone)]
pub struct ToolGovernanceConfig {
    /// Default execution timeout applied when the context has no deadline.
    pub default_timeout: Option<Duration>,
    /// Enforce permissions declared by tools.
    pub enforce_permissions: bool,
    /// Require human approval for tools that declare `requires_confirmation`.
    pub enforce_approval: bool,
    /// Enable idempotency replay when the context carries a key.
    pub enable_idempotency: bool,
    /// Metadata key that triggers automatic outbox emission on success.
    pub auto_outbox_topic_key: String,
}

impl Default for ToolGovernanceConfig {
    fn default() -> Self {
        Self {
            default_timeout: Some(Duration::from_secs(60)),
            enforce_permissions: true,
            enforce_approval: true,
            enable_idempotency: true,
            auto_outbox_topic_key: "outbox_topic".to_string(),
        }
    }
}

/// Governs tool execution: permissions, approval, timeouts, cancellation,
/// idempotency, outbox emission and compensation.
pub struct ToolGovernor {
    idempotency_store: Arc<dyn ToolIdempotencyStore>,
    outbox_store: Arc<dyn OutboxStore>,
    approval_provider: Option<Arc<dyn ToolApprovalProvider>>,
    compensations: RwLock<HashMap<String, Arc<dyn CompensationHandler>>>,
    config: ToolGovernanceConfig,
}

impl ToolGovernor {
    /// Create a governor with explicit stores and default configuration.
    pub fn new(
        idempotency_store: Arc<dyn ToolIdempotencyStore>,
        outbox_store: Arc<dyn OutboxStore>,
    ) -> Self {
        Self {
            idempotency_store,
            outbox_store,
            approval_provider: None,
            compensations: RwLock::new(HashMap::new()),
            config: ToolGovernanceConfig::default(),
        }
    }

    /// Create a governor backed by in-memory stores.
    pub fn in_memory() -> Self {
        Self::new(
            Arc::new(InMemoryIdempotencyStore::new()),
            Arc::new(InMemoryOutboxStore::new()),
        )
    }

    /// Attach a human approval provider.
    pub fn with_approval_provider(mut self, provider: Arc<dyn ToolApprovalProvider>) -> Self {
        self.approval_provider = Some(provider);
        self
    }

    /// Replace the governance configuration.
    pub fn with_config(mut self, config: ToolGovernanceConfig) -> Self {
        self.config = config;
        self
    }

    /// Register a compensation handler for a tool.
    pub fn with_compensation(
        self,
        tool_name: impl Into<String>,
        handler: Arc<dyn CompensationHandler>,
    ) -> Self {
        self.register_compensation(tool_name, handler);
        self
    }

    /// Register a compensation handler for a tool.
    pub fn register_compensation(
        &self,
        tool_name: impl Into<String>,
        handler: Arc<dyn CompensationHandler>,
    ) {
        self.compensations.write().insert(tool_name.into(), handler);
    }

    /// Access the active configuration.
    pub fn config(&self) -> &ToolGovernanceConfig {
        &self.config
    }

    /// Access the idempotency store.
    pub fn idempotency_store(&self) -> Arc<dyn ToolIdempotencyStore> {
        self.idempotency_store.clone()
    }

    /// Access the outbox store.
    pub fn outbox_store(&self) -> Arc<dyn OutboxStore> {
        self.outbox_store.clone()
    }

    /// Enqueue an outbox entry, mapping kernel errors to plugin errors.
    pub async fn enqueue_outbox(&self, entry: OutboxEntry) -> PluginResult<()> {
        self.outbox_store
            .enqueue(entry)
            .await
            .map_err(map_agent_error)
    }

    /// Invoke the compensation handler registered for `tool_name`, if any.
    pub async fn compensate(
        &self,
        tool_name: &str,
        ctx: &ToolContext,
        input: &Value,
        output: &Value,
    ) -> PluginResult<()> {
        let handler = self.compensations.read().get(tool_name).cloned();
        if let Some(handler) = handler {
            handler
                .compensate(ctx, input, output)
                .await
                .map_err(map_agent_error)?;
        }
        Ok(())
    }

    /// Execute `operation` under the full governance pipeline.
    ///
    /// Order of enforcement: active context (cancel/deadline) -> permissions ->
    /// approval -> idempotency acquisition -> timeout/cancellation -> outcome
    /// recording (idempotency result, outbox emission, compensation on error).
    #[allow(clippy::too_many_arguments)]
    pub async fn execute_governed<F, Fut>(
        &self,
        tool_name: &str,
        arguments: &Value,
        required_permissions: &[String],
        requires_confirmation: bool,
        ctx: &ToolContext,
        operation: F,
    ) -> PluginResult<Value>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = PluginResult<Value>>,
    {
        ctx.check_active().map_err(map_agent_error)?;

        let mut effective_ctx = ctx.clone();

        if self.config.enforce_permissions {
            effective_ctx
                .check_permissions(required_permissions)
                .map_err(map_agent_error)?;
        }

        if effective_ctx.approval_status == ToolApprovalStatus::Rejected {
            return Err(PluginError::ExecutionFailed(format!(
                "tool '{}' approval was rejected",
                tool_name
            )));
        }

        if self.config.enforce_approval
            && requires_confirmation
            && effective_ctx.approval_status != ToolApprovalStatus::Approved
        {
            match &self.approval_provider {
                Some(provider) => {
                    effective_ctx.approval_status = ToolApprovalStatus::Pending;
                    let request = ToolApprovalRequest::new(
                        effective_ctx.clone(),
                        tool_name.to_string(),
                        arguments.clone(),
                    );
                    let decision = provider
                        .request_approval(&request)
                        .await
                        .map_err(map_agent_error)?;
                    match decision {
                        ToolApprovalDecision::Approved { .. } => {
                            effective_ctx.approval_status = ToolApprovalStatus::Approved;
                        }
                        ToolApprovalDecision::Rejected { reason } => {
                            return Err(PluginError::ExecutionFailed(format!(
                                "tool '{}' approval rejected: {}",
                                tool_name, reason
                            )));
                        }
                        _ => {
                            return Err(PluginError::ExecutionFailed(format!(
                                "tool '{}' approval was not granted",
                                tool_name
                            )));
                        }
                    }
                }
                None => {
                    return Err(PluginError::ExecutionFailed(format!(
                        "tool '{}' requires human approval but no approval provider is configured",
                        tool_name
                    )));
                }
            }
        }

        let idempotency_key = if self.config.enable_idempotency {
            effective_ctx.idempotency_key.as_ref().map(|key| {
                format!(
                    "{}:{}:{}",
                    effective_ctx.tenant_id.as_deref().unwrap_or("-"),
                    tool_name,
                    key
                )
            })
        } else {
            None
        };

        if let Some(key) = &idempotency_key {
            match self
                .idempotency_store
                .try_acquire(key, tool_name, effective_ctx.tenant_id.as_deref())
                .await
                .map_err(map_agent_error)?
            {
                IdempotencyAcquire::Acquired => {}
                IdempotencyAcquire::Completed(result) => return Ok(result),
                IdempotencyAcquire::InProgress => {
                    return Err(PluginError::ExecutionFailed(format!(
                        "idempotent tool call '{}' with key '{}' is already in progress",
                        tool_name, key
                    )));
                }
                _ => {}
            }
        }

        let timeout_duration = match (effective_ctx.remaining_time(), self.config.default_timeout) {
            (Some(remaining), Some(default_timeout)) => Some(remaining.min(default_timeout)),
            (Some(remaining), None) => Some(remaining),
            (None, default_timeout) => default_timeout,
        };

        let cancel_token = effective_ctx.cancellation_token.clone();
        let future = operation();
        let outcome: PluginResult<Value> = match timeout_duration {
            Some(duration) => {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => Err(PluginError::ExecutionFailed(format!(
                        "tool '{}' execution cancelled",
                        tool_name
                    ))),
                    result = tokio::time::timeout(duration, future) => match result {
                        Ok(result) => result,
                        Err(_) => Err(PluginError::ExecutionFailed(format!(
                            "tool '{}' timed out after {:?}",
                            tool_name, duration
                        ))),
                    },
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => Err(PluginError::ExecutionFailed(format!(
                        "tool '{}' execution cancelled",
                        tool_name
                    ))),
                    result = future => result,
                }
            }
        };

        match outcome {
            Ok(value) => {
                if let Some(key) = &idempotency_key {
                    self.idempotency_store
                        .complete(key, &value)
                        .await
                        .map_err(map_agent_error)?;
                }

                if let Some(topic) = effective_ctx.metadata_str(&self.config.auto_outbox_topic_key)
                {
                    let mut entry = OutboxEntry::new(topic.to_string(), value.clone())
                        .with_metadata("tool", serde_json::json!(tool_name))
                        .with_metadata(
                            "idempotency_key",
                            idempotency_key
                                .as_ref()
                                .map(|key| serde_json::json!(key))
                                .unwrap_or(Value::Null),
                        );
                    if let Some(tenant_id) = &effective_ctx.tenant_id {
                        entry = entry.with_tenant(tenant_id.clone());
                    }
                    self.outbox_store
                        .enqueue(entry)
                        .await
                        .map_err(map_agent_error)?;
                }

                Ok(value)
            }
            Err(error) => {
                if let Some(key) = &idempotency_key {
                    let _ = self.idempotency_store.fail(key, &error.to_string()).await;
                }

                let compensation = self.compensations.read().get(tool_name).cloned();
                if let Some(handler) = compensation
                    && let Err(compensation_error) = handler
                        .compensate(&effective_ctx, arguments, &Value::Null)
                        .await
                {
                    tracing::warn!(
                        "compensation for tool '{}' failed: {}",
                        tool_name,
                        compensation_error
                    );
                }

                Err(error)
            }
        }
    }
}

fn map_agent_error(error: AgentError) -> PluginError {
    match error {
        AgentError::PermissionDenied(message) => {
            PluginError::ExecutionFailed(format!("permission denied: {}", message))
        }
        AgentError::ApprovalRequired(message) => {
            PluginError::ExecutionFailed(format!("approval required: {}", message))
        }
        AgentError::ApprovalRejected(message) => {
            PluginError::ExecutionFailed(format!("approval rejected: {}", message))
        }
        AgentError::Timeout { duration_ms } => PluginError::ExecutionFailed(format!(
            "tool execution timed out after {}ms",
            duration_ms
        )),
        AgentError::Interrupted => {
            PluginError::ExecutionFailed("tool execution interrupted".into())
        }
        other => PluginError::ExecutionFailed(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ToolCall, ToolDefinition, ToolExecutor, ToolPlugin};
    use mofa_kernel::agent::components::governance::ToolApprovalDecision;
    use mofa_kernel::agent::error::AgentResult;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex as AsyncMutex;

    #[derive(Clone)]
    struct TestTool {
        definition: ToolDefinition,
        required_permissions: Vec<String>,
        requires_confirmation: bool,
        executions: Arc<AtomicUsize>,
        last_context: Arc<AsyncMutex<Option<ToolContext>>>,
        delay: Option<Duration>,
        should_fail: bool,
    }

    impl TestTool {
        fn new(name: &str) -> Self {
            Self {
                definition: ToolDefinition {
                    name: name.to_string(),
                    description: "test tool".to_string(),
                    parameters: serde_json::json!({"type": "object"}),
                    requires_confirmation: false,
                },
                required_permissions: Vec::new(),
                requires_confirmation: false,
                executions: Arc::new(AtomicUsize::new(0)),
                last_context: Arc::new(AsyncMutex::new(None)),
                delay: None,
                should_fail: false,
            }
        }

        fn with_permissions(mut self, permissions: &[&str]) -> Self {
            self.required_permissions = permissions.iter().map(|p| p.to_string()).collect();
            self
        }

        fn requiring_confirmation(mut self) -> Self {
            self.requires_confirmation = true;
            self.definition.requires_confirmation = true;
            self
        }

        fn with_delay(mut self, delay: Duration) -> Self {
            self.delay = Some(delay);
            self
        }

        fn failing(mut self) -> Self {
            self.should_fail = true;
            self
        }
    }

    #[async_trait::async_trait]
    impl ToolExecutor for TestTool {
        fn definition(&self) -> &ToolDefinition {
            &self.definition
        }

        fn required_permissions(&self) -> Vec<String> {
            self.required_permissions.clone()
        }

        fn requires_confirmation(&self) -> bool {
            self.requires_confirmation
        }

        async fn execute(&self, arguments: Value) -> PluginResult<Value> {
            self.execute_with_context(arguments, &ToolContext::new())
                .await
        }

        async fn execute_with_context(
            &self,
            arguments: Value,
            ctx: &ToolContext,
        ) -> PluginResult<Value> {
            let count = self.executions.fetch_add(1, Ordering::SeqCst) + 1;
            *self.last_context.lock().await = Some(ctx.clone());
            if let Some(delay) = self.delay {
                tokio::time::sleep(delay).await;
            }
            if self.should_fail {
                return Err(PluginError::ExecutionFailed("boom".to_string()));
            }
            Ok(serde_json::json!({"arguments": arguments, "count": count}))
        }
    }

    #[derive(Default)]
    struct MockApprovalProvider {
        decision: Option<ToolApprovalDecision>,
        requests: Mutex<Vec<ToolApprovalRequest>>,
    }

    impl MockApprovalProvider {
        fn approving() -> Self {
            Self {
                decision: Some(ToolApprovalDecision::approved(None)),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn rejecting() -> Self {
            Self {
                decision: Some(ToolApprovalDecision::rejected("not allowed")),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait::async_trait]
    impl ToolApprovalProvider for MockApprovalProvider {
        async fn request_approval(
            &self,
            request: &ToolApprovalRequest,
        ) -> AgentResult<ToolApprovalDecision> {
            self.requests.lock().push(request.clone());
            Ok(self
                .decision
                .clone()
                .unwrap_or_else(|| ToolApprovalDecision::rejected("no decision")))
        }
    }

    #[derive(Default)]
    struct RecordingCompensation {
        calls: AtomicUsize,
        last_input: Mutex<Option<Value>>,
    }

    #[async_trait::async_trait]
    impl CompensationHandler for RecordingCompensation {
        async fn compensate(
            &self,
            _ctx: &ToolContext,
            input: &Value,
            _output: &Value,
        ) -> AgentResult<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            *self.last_input.lock() = Some(input.clone());
            Ok(())
        }
    }

    fn call(name: &str, id: &str) -> ToolCall {
        ToolCall {
            name: name.to_string(),
            arguments: serde_json::json!({"value": 42}),
            call_id: id.to_string(),
        }
    }

    #[test]
    fn in_memory_idempotency_store_lifecycle() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let store = InMemoryIdempotencyStore::new();
            assert!(store.is_empty());

            assert!(matches!(
                store.try_acquire("k1", "tool", Some("t1")).await.unwrap(),
                IdempotencyAcquire::Acquired
            ));
            assert!(matches!(
                store.try_acquire("k1", "tool", Some("t1")).await.unwrap(),
                IdempotencyAcquire::InProgress
            ));

            store
                .complete("k1", &serde_json::json!({"ok": true}))
                .await
                .unwrap();
            match store.try_acquire("k1", "tool", Some("t1")).await.unwrap() {
                IdempotencyAcquire::Completed(value) => {
                    assert_eq!(value, serde_json::json!({"ok": true}))
                }
                other => panic!("expected completed, got {other:?}"),
            }

            store.try_acquire("k2", "tool", None).await.unwrap();
            store.fail("k2", "boom").await.unwrap();
            let record = store.get("k2").await.unwrap().unwrap();
            assert_eq!(record.status, IdempotencyStatus::Failed);
            // Failed keys can be retried.
            assert!(matches!(
                store.try_acquire("k2", "tool", None).await.unwrap(),
                IdempotencyAcquire::Acquired
            ));
        });
    }

    #[tokio::test]
    async fn governance_enforces_permissions_and_deadline() {
        let mut plugin = ToolPlugin::new("governed-perm");
        plugin.register_tool(TestTool::new("query").with_permissions(&["data:read"]));
        plugin.set_governor(Arc::new(ToolGovernor::in_memory()));

        let denied = plugin
            .call_tool_with_context(call("query", "c1"), &ToolContext::new())
            .await
            .unwrap();
        assert!(!denied.success);
        assert!(
            denied
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("permission denied")
        );

        let expired = ToolContext::new()
            .with_permission("data:read")
            .with_timeout(Duration::from_millis(0));
        let timed_out = plugin
            .call_tool_with_context(call("query", "c2"), &expired)
            .await
            .unwrap();
        assert!(!timed_out.success);
        assert!(
            timed_out
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("timed out")
        );

        let allowed = ToolContext::new().with_permission("data:read");
        let ok = plugin
            .call_tool_with_context(call("query", "c3"), &allowed)
            .await
            .unwrap();
        assert!(ok.success);
        assert_eq!(ok.result["count"], 1);
    }

    #[tokio::test]
    async fn governance_hitl_approval_and_legacy_call_compat() {
        let provider = Arc::new(MockApprovalProvider::rejecting());
        let mut plugin = ToolPlugin::new("governed-hitl");
        plugin.register_tool(TestTool::new("danger").requiring_confirmation());
        plugin.set_governor(Arc::new(
            ToolGovernor::in_memory().with_approval_provider(provider.clone()),
        ));

        let rejected = plugin
            .call_tool_with_context(call("danger", "c1"), &ToolContext::new())
            .await
            .unwrap();
        assert!(!rejected.success);
        assert!(
            rejected
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("rejected")
        );
        assert_eq!(provider.requests.lock().len(), 1);

        let approving_provider = Arc::new(MockApprovalProvider::approving());
        let mut approved_plugin = ToolPlugin::new("governed-hitl-ok");
        approved_plugin.register_tool(TestTool::new("danger").requiring_confirmation());
        approved_plugin.set_governor(Arc::new(
            ToolGovernor::in_memory().with_approval_provider(approving_provider.clone()),
        ));
        let approved = approved_plugin
            .call_tool_with_context(call("danger", "c2"), &ToolContext::new())
            .await
            .unwrap();
        assert!(approved.success);
        assert_eq!(approving_provider.requests.lock().len(), 1);

        // Pre-approved context bypasses the provider.
        let preapproved = approved_plugin
            .call_tool_with_context(
                call("danger", "c3"),
                &ToolContext::new().with_approval_status(ToolApprovalStatus::Approved),
            )
            .await
            .unwrap();
        assert!(preapproved.success);
        assert_eq!(approving_provider.requests.lock().len(), 1);

        // Legacy `call_tool` without context keeps working for
        // `requires_confirmation: true` tools.
        let legacy = plugin.call_tool(call("danger", "legacy")).await.unwrap();
        assert!(legacy.success);
    }

    #[tokio::test]
    async fn governance_idempotency_replay_outbox_and_compensation() {
        let outbox = Arc::new(InMemoryOutboxStore::new());
        let idempotency = Arc::new(InMemoryIdempotencyStore::new());
        let governor = Arc::new(
            ToolGovernor::new(idempotency.clone(), outbox.clone())
                .with_approval_provider(Arc::new(MockApprovalProvider::approving())),
        );
        let compensation = Arc::new(RecordingCompensation::default());

        let tool = TestTool::new("mutate").with_permissions(&["data:write"]);
        let executions = tool.executions.clone();
        let mut plugin = ToolPlugin::new("governed-idem");
        plugin.register_tool(tool);
        plugin.register_tool(
            TestTool::new("failing")
                .with_permissions(&["data:write"])
                .failing(),
        );
        plugin.set_governor(governor.clone());
        governor.register_compensation("failing", compensation.clone());

        let ctx = ToolContext::new()
            .with_tenant("tenant-1")
            .with_permission("data:write")
            .with_idempotency_key("req-1")
            .with_metadata("outbox_topic", serde_json::json!("billing.events"));

        let first = plugin
            .call_tool_with_context(call("mutate", "c1"), &ctx)
            .await
            .unwrap();
        assert!(first.success);
        assert_eq!(first.result["count"], 1);

        let second = plugin
            .call_tool_with_context(call("mutate", "c2"), &ctx)
            .await
            .unwrap();
        assert!(second.success);
        assert_eq!(second.result, first.result);
        assert_eq!(executions.load(Ordering::SeqCst), 1);

        let pending = outbox.list_pending(10).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].topic, "billing.events");
        assert_eq!(pending[0].tenant_id.as_deref(), Some("tenant-1"));
        assert_eq!(pending[0].payload, first.result);

        let failure_ctx = ToolContext::new()
            .with_tenant("tenant-1")
            .with_permission("data:write")
            .with_idempotency_key("req-fail");
        let failed = plugin
            .call_tool_with_context(call("failing", "c3"), &failure_ctx)
            .await
            .unwrap();
        assert!(!failed.success);
        assert_eq!(compensation.calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            compensation.last_input.lock().as_ref(),
            Some(&serde_json::json!({"value": 42}))
        );
        let record = idempotency
            .get("tenant-1:failing:req-fail")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(record.status, IdempotencyStatus::Failed);
    }

    #[tokio::test]
    async fn governance_timeout_and_cancellation() {
        let mut plugin = ToolPlugin::new("governed-timeout");
        plugin.register_tool(TestTool::new("slow").with_delay(Duration::from_secs(5)));
        plugin.set_governor(Arc::new(ToolGovernor::in_memory()));

        let timed_out = plugin
            .call_tool_with_context(
                call("slow", "c1"),
                &ToolContext::new().with_timeout(Duration::from_millis(30)),
            )
            .await
            .unwrap();
        assert!(!timed_out.success);
        assert!(
            timed_out
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("timed out")
        );

        let token = tokio_util::sync::CancellationToken::new();
        let cancel_handle = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_handle.cancel();
        });
        let cancelled = plugin
            .call_tool_with_context(
                call("slow", "c2"),
                &ToolContext::new()
                    .with_cancellation_token(token)
                    .with_timeout(Duration::from_secs(5)),
            )
            .await
            .unwrap();
        assert!(!cancelled.success);
        assert!(
            cancelled
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("cancelled")
        );
    }
}
