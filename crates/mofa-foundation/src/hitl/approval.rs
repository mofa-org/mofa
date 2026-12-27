//! Human-in-the-Loop tool approval provider.
//!
//! Bridges the kernel governance [`ToolApprovalProvider`] contract onto the
//! foundation HITL review workflow (`ReviewManager` / `ToolReviewHandler`).

use crate::hitl::handlers::ToolReviewHandler;
use crate::hitl::manager::ReviewManager;
use async_trait::async_trait;
use mofa_kernel::agent::components::governance::{
    ToolApprovalDecision, ToolApprovalProvider, ToolApprovalRequest, ToolContext,
};
use mofa_kernel::agent::error::{AgentError, AgentResult};
use mofa_kernel::hitl::{ExecutionStep, ExecutionTrace, ReviewContext, ReviewResponse};
use std::collections::HashMap;
use std::sync::Arc;

/// [`ToolApprovalProvider`] backed by the foundation HITL review queue.
///
/// Sensitive tool calls create an `Approval` review request, block until a
/// reviewer resolves it (or the tool context is cancelled / past deadline),
/// and translate the review response into a governance decision.
pub struct HitlToolApprovalProvider {
    handler: Arc<ToolReviewHandler>,
}

impl HitlToolApprovalProvider {
    /// Create a provider from an existing tool review handler.
    pub fn new(handler: Arc<ToolReviewHandler>) -> Self {
        Self { handler }
    }

    /// Create a provider that submits reviews through `manager`.
    pub fn from_manager(manager: Arc<ReviewManager>) -> Self {
        Self::new(Arc::new(ToolReviewHandler::new(manager)))
    }

    fn execution_id(ctx: &ToolContext, tool_name: &str) -> String {
        ctx.run_id
            .clone()
            .or_else(|| ctx.task_id.clone())
            .or_else(|| ctx.tool_call_id.clone())
            .or_else(|| ctx.session_id.clone())
            .unwrap_or_else(|| format!("tool:{}", tool_name))
    }
}

fn build_review_context(request: &ToolApprovalRequest) -> ReviewContext {
    let mut metadata = HashMap::new();
    if let Some(tool_call_id) = &request.context.tool_call_id {
        metadata.insert("tool_call_id".to_string(), serde_json::json!(tool_call_id));
    }
    if let Some(tenant_id) = &request.context.tenant_id {
        metadata.insert("tenant_id".to_string(), serde_json::json!(tenant_id));
    }
    if let Some(user_id) = &request.context.user_id {
        metadata.insert("user_id".to_string(), serde_json::json!(user_id));
    }
    if let Some(idempotency_key) = &request.context.idempotency_key {
        metadata.insert(
            "idempotency_key".to_string(),
            serde_json::json!(idempotency_key),
        );
    }

    let trace = ExecutionTrace {
        steps: vec![ExecutionStep {
            step_id: format!("tool:{}", request.tool_name),
            step_type: "tool_call".to_string(),
            timestamp_ms: chrono::Utc::now().timestamp_millis() as u64,
            input: Some(request.arguments.clone()),
            output: None,
            metadata: HashMap::new(),
        }],
        duration_ms: 0,
    };

    let mut context = ReviewContext::new(trace, request.arguments.clone());
    context.additional = metadata;
    context
}

#[async_trait]
impl ToolApprovalProvider for HitlToolApprovalProvider {
    async fn request_approval(
        &self,
        request: &ToolApprovalRequest,
    ) -> AgentResult<ToolApprovalDecision> {
        let ctx = &request.context;
        ctx.check_active()?;

        let execution_id = Self::execution_id(ctx, &request.tool_name);
        let review_context = build_review_context(request);

        let review_id = self
            .handler
            .request_tool_call_review(
                &execution_id,
                &request.tool_name,
                request.arguments.clone(),
                review_context,
            )
            .await
            .map_err(|e| AgentError::ApprovalRequired(e.to_string()))?;

        let wait = self.handler.wait_for_review(&review_id);
        let response = match ctx.remaining_time() {
            Some(remaining) => {
                tokio::select! {
                    biased;
                    _ = ctx.cancellation_token.cancelled() => {
                        return Err(AgentError::Interrupted);
                    }
                    result = tokio::time::timeout(remaining, wait) => {
                        match result {
                            Ok(inner) => inner.map_err(|e| AgentError::ApprovalRequired(e.to_string()))?,
                            Err(_) => {
                                return Err(AgentError::Timeout {
                                    duration_ms: remaining.as_millis() as u64,
                                });
                            }
                        }
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = ctx.cancellation_token.cancelled() => {
                        return Err(AgentError::Interrupted);
                    }
                    result = wait => result.map_err(|e| AgentError::ApprovalRequired(e.to_string()))?,
                }
            }
        };

        match response {
            ReviewResponse::Approved { comment } => Ok(ToolApprovalDecision::approved(comment)),
            ReviewResponse::Rejected { reason, comment } => {
                let reason = match comment {
                    Some(comment) if !comment.is_empty() => format!("{}: {}", reason, comment),
                    _ => reason,
                };
                Ok(ToolApprovalDecision::rejected(reason))
            }
            ReviewResponse::ChangesRequested { changes, .. } => Ok(ToolApprovalDecision::rejected(
                format!("changes requested: {}", changes),
            )),
            ReviewResponse::Deferred { reason } => Err(AgentError::ApprovalRequired(format!(
                "review deferred: {}",
                reason
            ))),
            other => Err(AgentError::ApprovalRejected(format!("{:?}", other))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hitl::manager::ReviewManagerConfig;
    use crate::hitl::notifier::ReviewNotifier;
    use crate::hitl::policy_engine::ReviewPolicyEngine;
    use crate::hitl::store::InMemoryReviewStore;
    use mofa_kernel::hitl::{ReviewResponse, ReviewStatus, ReviewType};
    use std::time::Duration;

    fn manager() -> Arc<ReviewManager> {
        Arc::new(ReviewManager::new(
            Arc::new(InMemoryReviewStore::new()),
            Arc::new(ReviewNotifier::new(Vec::new())),
            Arc::new(ReviewPolicyEngine::new(Vec::new())),
            None,
            ReviewManagerConfig::default(),
        ))
    }

    fn sample_request() -> ToolApprovalRequest {
        ToolApprovalRequest::new(
            ToolContext::new()
                .with_tenant("tenant-1")
                .with_user("user-1")
                .with_tool_call("call-1")
                .with_timeout(Duration::from_secs(5)),
            "postgres_execute",
            serde_json::json!({"query": "DELETE FROM ledger"}),
        )
    }

    #[tokio::test]
    async fn approval_provider_waits_and_maps_approved_response() {
        let manager = manager();
        let provider = HitlToolApprovalProvider::from_manager(manager.clone());

        let resolver = tokio::spawn({
            let manager = manager.clone();
            async move {
                for _ in 0..100 {
                    let pending = manager.list_pending(None, Some(1)).await.unwrap();
                    if let Some(review) = pending.first() {
                        assert_eq!(review.review_type, ReviewType::Approval);
                        assert_eq!(review.node_id.as_deref(), Some("tool:postgres_execute"));
                        manager
                            .resolve_review(
                                &review.id,
                                ReviewResponse::Approved {
                                    comment: Some("looks good".to_string()),
                                },
                                "reviewer-1".to_string(),
                            )
                            .await
                            .unwrap();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("review was never requested");
            }
        });

        let decision = provider.request_approval(&sample_request()).await.unwrap();
        resolver.await.unwrap();
        assert_eq!(
            decision,
            ToolApprovalDecision::approved(Some("looks good".to_string()))
        );
    }

    #[tokio::test]
    async fn approval_provider_maps_rejection() {
        let manager = manager();
        let provider = HitlToolApprovalProvider::from_manager(manager.clone());

        let resolver = tokio::spawn({
            let manager = manager.clone();
            async move {
                for _ in 0..100 {
                    let pending = manager.list_pending(None, Some(1)).await.unwrap();
                    if let Some(review) = pending.first() {
                        manager
                            .resolve_review(
                                &review.id,
                                ReviewResponse::Rejected {
                                    reason: "unsafe".to_string(),
                                    comment: None,
                                },
                                "reviewer-1".to_string(),
                            )
                            .await
                            .unwrap();
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("review was never requested");
            }
        });

        let decision = provider.request_approval(&sample_request()).await.unwrap();
        resolver.await.unwrap();
        assert!(!decision.is_approved());
        assert!(matches!(
            decision,
            ToolApprovalDecision::Rejected { ref reason } if reason == "unsafe"
        ));
    }

    #[tokio::test]
    async fn approval_provider_respects_cancellation_and_keeps_pending_status() {
        let manager = manager();
        let provider = HitlToolApprovalProvider::from_manager(manager.clone());
        let token = tokio_util::sync::CancellationToken::new();
        let cancel = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.cancel();
        });

        let mut request = sample_request();
        request.context = request.context.with_cancellation_token(token);
        let err = provider.request_approval(&request).await.unwrap_err();
        assert!(matches!(err, AgentError::Interrupted));

        let pending = manager.list_pending(None, Some(10)).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].status, ReviewStatus::Pending);
    }

    mod governor_integration {
        use super::*;
        use mofa_kernel::agent::components::governance::ToolApprovalStatus;
        use mofa_kernel::plugin::PluginResult;
        use mofa_plugins::{ToolCall, ToolDefinition, ToolExecutor, ToolGovernor, ToolPlugin};
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct WriteTool {
            definition: ToolDefinition,
            calls: Arc<AtomicUsize>,
            seen: Arc<Mutex<Option<ToolContext>>>,
        }

        impl WriteTool {
            fn new() -> Self {
                Self {
                    definition: ToolDefinition {
                        name: "postgres_execute".to_string(),
                        description: "Write a row".to_string(),
                        parameters: serde_json::json!({
                            "type": "object",
                            "properties": { "query": { "type": "string" } },
                            "required": ["query"]
                        }),
                        requires_confirmation: true,
                    },
                    calls: Arc::new(AtomicUsize::new(0)),
                    seen: Arc::new(Mutex::new(None)),
                }
            }
        }

        #[async_trait::async_trait]
        impl ToolExecutor for WriteTool {
            fn definition(&self) -> &ToolDefinition {
                &self.definition
            }

            fn required_permissions(&self) -> Vec<String> {
                vec!["data:write".to_string()]
            }

            async fn execute(
                &self,
                _arguments: serde_json::Value,
            ) -> PluginResult<serde_json::Value> {
                Err(mofa_kernel::plugin::PluginError::ExecutionFailed(
                    "governed tool should be called through execute_with_context".to_string(),
                ))
            }

            async fn execute_with_context(
                &self,
                arguments: serde_json::Value,
                ctx: &ToolContext,
            ) -> PluginResult<serde_json::Value> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                *self.seen.lock().unwrap() = Some(ctx.clone());
                Ok(serde_json::json!({
                    "written": true,
                    "query": arguments["query"],
                    "approval_status": ctx.approval_status
                }))
            }
        }

        fn governed_plugin(manager: Arc<ReviewManager>) -> (ToolPlugin, WriteTool) {
            let provider = Arc::new(HitlToolApprovalProvider::from_manager(manager));
            let governor = ToolGovernor::in_memory().with_approval_provider(provider);
            let tool = WriteTool::new();
            let mut plugin = ToolPlugin::new("hitl-governance").with_governor(Arc::new(governor));
            plugin.register_tool(tool.clone());
            (plugin, tool)
        }

        fn write_context() -> ToolContext {
            ToolContext::new()
                .with_tenant("tenant-1")
                .with_user("user-1")
                .with_tool_call("call-1")
                .with_idempotency_key("write-1")
                .with_permission("data:write")
                .with_timeout(Duration::from_secs(5))
        }

        fn write_call() -> ToolCall {
            ToolCall {
                name: "postgres_execute".to_string(),
                arguments: serde_json::json!({"query": "UPDATE ledger SET amount = 10"}),
                call_id: "call-1".to_string(),
            }
        }

        #[tokio::test]
        async fn governor_routes_confirmation_tool_through_hitl_and_executes_when_approved() {
            let manager = manager();
            let (mut plugin, tool) = governed_plugin(manager.clone());

            let reviewer = {
                let manager = manager.clone();
                tokio::spawn(async move {
                    for _ in 0..200 {
                        let pending = manager.list_pending(None, Some(1)).await.unwrap();
                        if let Some(review) = pending.first() {
                            assert_eq!(review.node_id.as_deref(), Some("tool:postgres_execute"));
                            assert_eq!(
                                review.metadata.custom.get("tool_name"),
                                Some(&serde_json::json!("postgres_execute"))
                            );
                            assert_eq!(
                                review.context.additional.get("tenant_id"),
                                Some(&serde_json::json!("tenant-1"))
                            );
                            assert_eq!(
                                review.context.additional.get("user_id"),
                                Some(&serde_json::json!("user-1"))
                            );
                            assert_eq!(
                                review.context.additional.get("tool_call_id"),
                                Some(&serde_json::json!("call-1"))
                            );
                            assert_eq!(
                                review.context.additional.get("idempotency_key"),
                                Some(&serde_json::json!("write-1"))
                            );
                            manager
                                .resolve_review(
                                    &review.id,
                                    ReviewResponse::Approved {
                                        comment: Some("approved".to_string()),
                                    },
                                    "reviewer-1".to_string(),
                                )
                                .await
                                .unwrap();
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    panic!("review was never requested");
                })
            };

            let result = plugin
                .call_tool_with_context(write_call(), &write_context())
                .await
                .unwrap();
            reviewer.await.unwrap();
            assert!(result.success, "error: {:?}", result.error);
            assert_eq!(result.result["written"], true);
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            let seen = tool.seen.lock().unwrap().clone().expect("context seen");
            assert_eq!(seen.tenant_id.as_deref(), Some("tenant-1"));
            assert_eq!(seen.idempotency_key.as_deref(), Some("write-1"));
            assert!(seen.has_permission("data:write"));
        }

        #[tokio::test]
        async fn governor_blocks_confirmation_tool_when_hitl_rejects() {
            let manager = manager();
            let (mut plugin, tool) = governed_plugin(manager.clone());

            let reviewer = {
                let manager = manager.clone();
                tokio::spawn(async move {
                    for _ in 0..200 {
                        let pending = manager.list_pending(None, Some(1)).await.unwrap();
                        if let Some(review) = pending.first() {
                            manager
                                .resolve_review(
                                    &review.id,
                                    ReviewResponse::Rejected {
                                        reason: "policy violation".to_string(),
                                        comment: None,
                                    },
                                    "reviewer-1".to_string(),
                                )
                                .await
                                .unwrap();
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    panic!("review was never requested");
                })
            };

            let result = plugin
                .call_tool_with_context(write_call(), &write_context())
                .await
                .unwrap();
            reviewer.await.unwrap();
            assert!(!result.success);
            let error = result.error.unwrap_or_default();
            assert!(
                error.contains("policy violation"),
                "unexpected error: {error}"
            );
            assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn governor_still_enforces_permissions_and_preset_approval() {
            let manager = manager();
            let (mut plugin, tool) = governed_plugin(manager.clone());

            // Missing permission fails before requesting a review.
            let mut no_permission = write_context();
            no_permission.permissions.clear();
            let result = plugin
                .call_tool_with_context(write_call(), &no_permission)
                .await
                .unwrap();
            assert!(!result.success);
            let error = result.error.unwrap_or_default();
            assert!(error.contains("data:write"), "unexpected error: {error}");
            assert!(
                manager
                    .list_pending(None, Some(10))
                    .await
                    .unwrap()
                    .is_empty()
            );

            // Explicit approved status bypasses the provider.
            let approved = write_context().with_approval_status(ToolApprovalStatus::Approved);
            let result = plugin
                .call_tool_with_context(write_call(), &approved)
                .await
                .unwrap();
            assert!(result.success, "error: {:?}", result.error);
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            assert!(
                manager
                    .list_pending(None, Some(10))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }
}
