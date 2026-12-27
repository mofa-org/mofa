//! 工具组件
//! Tool components
//!
//! 从 kernel 层导入 Tool trait，提供具体实现和扩展
//! Import Tool trait from the kernel layer, providing concrete implementations and extensions

use async_trait::async_trait;
use mofa_kernel::agent::components::tool::{
    DynTool, ToolDescriptor, ToolExt as KernelToolExt, ToolInput, ToolMetadata, ToolRegistry,
    ToolResult,
};
use mofa_kernel::agent::context::AgentContext;
use mofa_kernel::agent::error::AgentResult;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::any::Any;
use std::collections::HashMap;
use std::sync::Arc;

// ============================================================================
// Foundation 层扩展类型
// Foundation layer extension types
// ============================================================================

/// Tool categories for organization and discovery
///
/// Foundation-specific extension for tool categorization
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolCategory {
    /// File operations (read, write, edit)
    File,
    /// Command execution (shell, scripts)
    Shell,
    /// Web operations (search, fetch)
    Web,
    /// Memory operations (read, write memory)
    Memory,
    /// Agent control (spawn, coordinate)
    Agent,
    /// Messaging and communication
    Communication,
    /// General purpose tools
    General,
    /// Custom tools
    Custom,
}

impl ToolCategory {
    /// Get the category as a string
    pub fn as_str(&self) -> &str {
        match self {
            Self::File => "file",
            Self::Shell => "shell",
            Self::Web => "web",
            Self::Memory => "memory",
            Self::Agent => "agent",
            Self::Communication => "communication",
            Self::General => "general",
            Self::Custom => "custom",
        }
    }

    /// Parse from string
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "file" => Some(Self::File),
            "shell" => Some(Self::Shell),
            "web" => Some(Self::Web),
            "memory" => Some(Self::Memory),
            "agent" => Some(Self::Agent),
            "communication" => Some(Self::Communication),
            "general" => Some(Self::General),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

/// 扩展的 Tool trait (Foundation 特有方法)
/// Extended Tool trait (Foundation-specific methods)
///
/// 注意：这是 Foundation 层提供的扩展 trait，不是 kernel 层的 Tool trait
/// Note: This is an extension trait provided by the Foundation layer, not the kernel layer's Tool trait
pub trait ToolExt: mofa_kernel::agent::components::tool::Tool {
    /// 工具分类
    /// Tool category
    fn category(&self) -> ToolCategory;

    /// 转换为 OpenAI function schema 格式 (兼容性方法)
    /// Convert to OpenAI function schema format (compatibility method)
    fn to_openai_schema(&self) -> Value {
        use mofa_kernel::agent::components::tool::Tool;
        json!({
            "type": "function",
            "function": {
                "name": self.name(),
                "description": self.description(),
                "parameters": self.parameters_schema()
            }
        })
    }

    /// Get this tool as `Any` for downcasting
    fn as_any(&self) -> &dyn Any;
}

// ============================================================================
// SimpleTool - Convenience trait for tools that don't need context
// ============================================================================

/// Simple tool trait for tools that don't need CoreAgentContext
///
/// This is a convenience trait for implementing simple tools that only need
/// the input parameters and don't require access to the agent context.
/// SimpleToolAdapter automatically implements the full Tool trait.
///
/// # Example
///
/// ```rust,ignore
/// use mofa_foundation::agent::components::tool::{SimpleTool, ToolInput, ToolResult};
/// use serde_json::json;
///
/// struct HelloTool;
///
/// impl SimpleTool for HelloTool {
///     fn name(&self) -> &str {
///         "hello"
///     }
///
///     fn description(&self) -> &str {
///         "Says hello to someone"
///     }
///
///     fn parameters_schema(&self) -> serde_json::Value {
///         json!({
///             "type": "object",
///             "properties": {
///                 "name": {"type": "string"}
///             },
///             "required": ["name"]
///         })
///     }
///
///     async fn execute(&self, input: ToolInput) -> ToolResult {
///         let name = input.get_str("name").unwrap_or("World");
///         ToolResult::success_text(format!("Hello, {}!", name))
///     }
/// }
/// ```
#[async_trait]
pub trait SimpleTool: Send + Sync {
    /// Get the tool's name
    fn name(&self) -> &str;

    /// Get the tool's description
    fn description(&self) -> &str;

    /// Get the JSON Schema for the tool's parameters
    fn parameters_schema(&self) -> Value;

    /// Execute the tool with given input (no context needed)
    async fn execute(&self, input: ToolInput) -> ToolResult;

    /// Get tool metadata (optional override)
    fn metadata(&self) -> ToolMetadata {
        ToolMetadata::default()
    }

    /// Get tool category (optional override)
    fn category(&self) -> ToolCategory {
        ToolCategory::Custom
    }
}

/// Adapter that implements the full Tool trait for SimpleTool
///
/// This adapter wraps a SimpleTool and implements the Tool trait by
/// ignoring the CoreAgentContext parameter.
pub struct SimpleToolAdapter<T: SimpleTool> {
    inner: T,
}

impl<T: SimpleTool> SimpleToolAdapter<T> {
    /// Create a new adapter from a SimpleTool
    pub fn new(inner: T) -> Self {
        Self { inner }
    }

    /// Get a reference to the inner tool
    pub fn inner(&self) -> &T {
        &self.inner
    }
}

#[async_trait]
impl<T: SimpleTool + Send + Sync + 'static> mofa_kernel::agent::components::tool::Tool
    for SimpleToolAdapter<T>
{
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters_schema(&self) -> Value {
        self.inner.parameters_schema()
    }

    async fn execute(&self, input: ToolInput, _ctx: &AgentContext) -> ToolResult {
        self.inner.execute(input).await
    }

    fn metadata(&self) -> ToolMetadata {
        self.inner.metadata()
    }
}

impl<T: SimpleTool + 'static> ToolExt for SimpleToolAdapter<T> {
    fn category(&self) -> ToolCategory {
        self.inner.category()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Convenience function to convert a SimpleTool into an Arc<dyn Tool>
///
/// # Example
///
/// ```rust,ignore
/// use mofa_foundation::agent::components::tool::{SimpleTool, as_tool};
/// use std::sync::Arc;
///
/// let tool = Arc::new(MySimpleTool);
/// let tool_ref = as_tool(tool);
/// registry.register(tool_ref)?;
/// ```
pub fn as_tool<T: SimpleTool + Send + Sync + 'static>(
    tool: T,
) -> Arc<dyn mofa_kernel::agent::components::tool::DynTool> {
    SimpleToolAdapter::new(tool).into_dynamic()
}

// ============================================================================
// 工具注册中心实现
// Tool registry implementation
// ============================================================================

/// 简单工具注册中心实现
/// Simple tool registry implementation
///
/// Foundation 层的具体实现
/// Concrete implementation of the Foundation layer
pub struct SimpleToolRegistry {
    tools: HashMap<String, Arc<dyn mofa_kernel::agent::components::tool::DynTool>>,
    /// Optional HITL review handler for tool execution reviews
    review_handler: Option<Arc<crate::hitl::handlers::ToolReviewHandler>>,
}

impl SimpleToolRegistry {
    /// 创建新的注册中心
    /// Create a new registry
    pub fn new() -> Self {
        Self {
            tools: HashMap::new(),
            review_handler: None,
        }
    }

    /// Attach a review manager for Human-in-the-Loop (HITL) support.
    ///
    /// When set, tool executions can be reviewed before/after execution.
    ///
    /// # Example
    ///
    /// ```rust,ignore
    /// use mofa_foundation::hitl::*;
    /// use mofa_foundation::agent::components::tool::SimpleToolRegistry;
    ///
    /// let store = Arc::new(InMemoryReviewStore::new());
    /// let manager = Arc::new(ReviewManager::new(...));
    /// let handler = Arc::new(ToolReviewHandler::new(manager));
    ///
    /// let mut registry = SimpleToolRegistry::new()
    ///     .with_review_manager(handler);
    /// ```
    pub fn with_review_manager(
        mut self,
        handler: Arc<crate::hitl::handlers::ToolReviewHandler>,
    ) -> Self {
        self.review_handler = Some(handler);
        self
    }

    /// Execute a tool with optional review support
    ///
    /// If a review handler is configured and the tool requires review,
    /// this will request a review before execution.
    ///
    /// Returns the tool result as JSON value (same as `execute_dynamic`).
    pub async fn execute_with_review(
        &self,
        name: &str,
        input: mofa_kernel::agent::components::tool::ToolInput,
        ctx: &mofa_kernel::agent::context::AgentContext,
        execution_id: &str,
    ) -> mofa_kernel::agent::error::AgentResult<serde_json::Value> {
        use mofa_kernel::agent::components::tool::ToolRegistry;
        use mofa_kernel::agent::error::AgentResult;
        use mofa_kernel::hitl::{ExecutionStep, ExecutionTrace, ReviewContext};
        use std::collections::HashMap;

        let tool = self.get(name).ok_or_else(|| {
            mofa_kernel::agent::error::AgentError::NotFound(format!("Tool '{}' not found", name))
        })?;

        // Check if review is needed (destructive operations or tools that
        // explicitly require human confirmation)
        let args_json = serde_json::to_value(&input.arguments).unwrap_or(serde_json::json!({}));
        if let Some(ref review_handler) = self.review_handler {
            // Check if tool requires review (e.g., DELETE operations or explicit confirmation)
            let tool_name = tool.name();
            let lowered = tool_name.to_lowercase();
            let requires_review = tool.requires_confirmation()
                || lowered.contains("delete")
                || lowered.contains("remove")
                || lowered.contains("drop");

            if requires_review {
                // Create review context
                let trace = ExecutionTrace {
                    steps: vec![ExecutionStep {
                        step_id: format!("tool:{}", tool_name),
                        step_type: "tool_call".to_string(),
                        timestamp_ms: chrono::Utc::now().timestamp_millis() as u64,
                        input: Some(args_json.clone()),
                        output: None,
                        metadata: HashMap::new(),
                    }],
                    duration_ms: 0,
                };
                let review_context = ReviewContext::new(trace, args_json.clone());

                // Request review
                match review_handler
                    .request_tool_call_review(
                        execution_id,
                        tool_name,
                        args_json.clone(),
                        review_context,
                    )
                    .await
                {
                    Ok(review_id) => {
                        tracing::info!(
                            "Tool execution review requested: {} - waiting for approval",
                            review_id.as_str()
                        );

                        // Wait for review resolution
                        match review_handler.wait_for_review(&review_id).await {
                            Ok(response) => match response {
                                mofa_kernel::hitl::ReviewResponse::Approved { .. } => {
                                    tracing::info!("Tool execution approved, proceeding");
                                }
                                mofa_kernel::hitl::ReviewResponse::Rejected { reason, .. } => {
                                    return Err(
                                        mofa_kernel::agent::error::AgentError::ExecutionFailed(
                                            format!("Tool execution rejected: {}", reason),
                                        ),
                                    );
                                }
                                _ => {
                                    return Err(
                                        mofa_kernel::agent::error::AgentError::ExecutionFailed(
                                            "Tool execution review not approved".to_string(),
                                        ),
                                    );
                                }
                            },
                            Err(e) => {
                                tracing::warn!("Review wait failed: {}, proceeding anyway", e);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("Failed to request review: {}, proceeding anyway", e);
                    }
                }
            }
        }

        // Execute tool, propagating the governance context when present
        match input.context.clone() {
            Some(tool_ctx) => {
                tool.execute_dynamic_with_context(args_json, ctx, &tool_ctx)
                    .await
            }
            None => tool.execute_dynamic(args_json, ctx).await,
        }
    }
}

impl Default for SimpleToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ToolRegistry for SimpleToolRegistry {
    fn register(
        &mut self,
        tool: Arc<dyn mofa_kernel::agent::components::tool::DynTool>,
    ) -> AgentResult<()> {
        self.tools.insert(tool.name().to_string(), tool);
        Ok(())
    }

    fn get(&self, name: &str) -> Option<Arc<dyn mofa_kernel::agent::components::tool::DynTool>> {
        self.tools.get(name).cloned()
    }

    fn unregister(&mut self, name: &str) -> AgentResult<bool> {
        Ok(self.tools.remove(name).is_some())
    }

    fn list(&self) -> Vec<ToolDescriptor> {
        self.tools
            .values()
            .map(|t| ToolDescriptor::from_dyn_tool(t.as_ref()))
            .collect()
    }

    fn list_names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    fn count(&self) -> usize {
        self.tools.len()
    }
}

// ============================================================================
// 内置工具
// Built-in tools
// ============================================================================

/// Echo 工具 (用于测试)
/// Echo tool (for testing)
pub struct EchoTool;

#[async_trait]
impl mofa_kernel::agent::components::tool::Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echo the input back as output"
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": {
                    "type": "string",
                    "description": "The message to echo"
                }
            },
            "required": ["message"]
        })
    }

    async fn execute(&self, input: ToolInput, _ctx: &AgentContext) -> ToolResult {
        if let Some(message) = input.get_str("message") {
            ToolResult::success_text(message)
        } else if let Some(raw) = &input.raw_input {
            ToolResult::success_text(raw)
        } else {
            ToolResult::failure("No message provided")
        }
    }
}

impl ToolExt for EchoTool {
    fn category(&self) -> ToolCategory {
        ToolCategory::General
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mofa_kernel::agent::components::tool::Tool; // Import Tool trait for method resolution

    #[tokio::test]
    async fn test_echo_tool() {
        let tool = EchoTool;
        let ctx = AgentContext::new("test");
        let input = ToolInput::from_json(json!({"message": "Hello!"}));

        let result = tool.execute(input, &ctx).await;
        assert!(result.success);
        assert_eq!(result.as_text(), Some("Hello!"));
    }

    #[test]
    fn test_tool_category() {
        let category = ToolCategory::File;
        assert_eq!(category.as_str(), "file");
        assert_eq!(ToolCategory::parse("file"), Some(ToolCategory::File));
    }

    #[test]
    fn test_tool_ext() {
        let tool = EchoTool;
        assert_eq!(tool.category(), ToolCategory::General);
        let schema = tool.to_openai_schema();
        assert_eq!(schema["function"]["name"], "echo");
    }

    #[tokio::test]
    async fn test_simple_tool_registry() {
        let mut registry = SimpleToolRegistry::new();
        registry.register(EchoTool.into_dynamic()).unwrap();

        assert!(registry.contains("echo"));
        assert_eq!(registry.count(), 1);

        let ctx = AgentContext::new("test");
        let result: mofa_kernel::agent::components::tool::ToolResult<serde_json::Value> = registry
            .execute(
                "echo",
                ToolInput::from_json(json!({"message": "test"})),
                &ctx,
            )
            .await
            .unwrap();

        assert!(result.success);
    }

    // SimpleTool tests
    struct TestSimpleTool {
        name: String,
    }

    #[async_trait]
    impl SimpleTool for TestSimpleTool {
        fn name(&self) -> &str {
            &self.name
        }

        fn description(&self) -> &str {
            "A test tool"
        }

        fn parameters_schema(&self) -> Value {
            json!({
                "type": "object",
                "properties": {
                    "value": {"type": "string"}
                }
            })
        }

        async fn execute(&self, input: ToolInput) -> ToolResult {
            if let Some(value) = input.get_str("value") {
                ToolResult::success_text(format!("Got: {}", value))
            } else {
                ToolResult::failure("No value provided")
            }
        }

        fn category(&self) -> ToolCategory {
            ToolCategory::Custom
        }
    }

    #[tokio::test]
    async fn test_simple_tool() {
        let tool = TestSimpleTool {
            name: "test_tool".to_string(),
        };
        let input = ToolInput::from_json(json!({"value": "hello"}));

        let result = tool.execute(input).await;
        assert!(result.success);
        assert_eq!(result.as_text(), Some("Got: hello"));
    }

    #[tokio::test]
    async fn test_simple_tool_adapter() {
        let simple_tool = TestSimpleTool {
            name: "test_adapter".to_string(),
        };
        let adapter = SimpleToolAdapter::new(simple_tool);

        assert_eq!(adapter.name(), "test_adapter");
        assert_eq!(adapter.description(), "A test tool");
        assert_eq!(adapter.category(), ToolCategory::Custom);

        let ctx = AgentContext::new("test");
        let input = ToolInput::from_json(json!({"value": "world"}));

        let result =
            mofa_kernel::agent::components::tool::Tool::execute(&adapter, input, &ctx).await;
        assert!(result.success);
        assert_eq!(result.as_text(), Some("Got: world"));
    }

    #[tokio::test]
    async fn test_as_tool_function() {
        let simple_tool = TestSimpleTool {
            name: "test_as_tool".to_string(),
        };
        let tool_ref = as_tool(simple_tool);

        let mut registry = SimpleToolRegistry::new();
        registry.register(tool_ref).unwrap();

        assert!(registry.contains("test_as_tool"));

        let ctx = AgentContext::new("test");
        let result: mofa_kernel::agent::components::tool::ToolResult<serde_json::Value> = registry
            .execute(
                "test_as_tool",
                ToolInput::from_json(json!({"value": "test"})),
                &ctx,
            )
            .await
            .unwrap();

        assert!(result.success);
    }

    mod hitl_review {
        use super::*;
        use crate::hitl::handlers::ToolReviewHandler;
        use crate::hitl::manager::{ReviewManager, ReviewManagerConfig};
        use crate::hitl::notifier::ReviewNotifier;
        use crate::hitl::policy_engine::ReviewPolicyEngine;
        use crate::hitl::store::InMemoryReviewStore;
        use mofa_kernel::agent::components::governance::ToolContext;
        use mofa_kernel::hitl::{ReviewRequestId, ReviewResponse};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        fn review_manager() -> Arc<ReviewManager> {
            Arc::new(ReviewManager::new(
                Arc::new(InMemoryReviewStore::new()),
                Arc::new(ReviewNotifier::new(Vec::new())),
                Arc::new(ReviewPolicyEngine::new(Vec::new())),
                None,
                ReviewManagerConfig::default(),
            ))
        }

        #[derive(Clone)]
        struct ConfirmationTool {
            calls: Arc<AtomicUsize>,
            seen_context: Arc<std::sync::Mutex<Option<ToolContext>>>,
            seen_input_context: Arc<std::sync::Mutex<Option<ToolContext>>>,
        }

        impl ConfirmationTool {
            fn new() -> Self {
                Self {
                    calls: Arc::new(AtomicUsize::new(0)),
                    seen_context: Arc::new(std::sync::Mutex::new(None)),
                    seen_input_context: Arc::new(std::sync::Mutex::new(None)),
                }
            }
        }

        #[async_trait]
        impl mofa_kernel::agent::components::tool::Tool for ConfirmationTool {
            fn name(&self) -> &str {
                "sensitive_action"
            }

            fn description(&self) -> &str {
                "Requires explicit human confirmation"
            }

            fn parameters_schema(&self) -> Value {
                json!({
                    "type": "object",
                    "properties": { "target": { "type": "string" } }
                })
            }

            fn requires_confirmation(&self) -> bool {
                true
            }

            async fn execute(&self, _input: ToolInput, _ctx: &AgentContext) -> ToolResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                ToolResult::success(json!({"executed": true, "via": "legacy"}))
            }

            async fn execute_with_context(
                &self,
                input: ToolInput,
                _ctx: &AgentContext,
                tool_ctx: &ToolContext,
            ) -> ToolResult {
                self.calls.fetch_add(1, Ordering::SeqCst);
                *self.seen_context.lock().unwrap() = Some(tool_ctx.clone());
                *self.seen_input_context.lock().unwrap() = input.context.clone();
                ToolResult::success(json!({
                    "executed": true,
                    "target": input.arguments["target"].clone()
                }))
            }
        }

        fn resolve_pending_review(
            manager: Arc<ReviewManager>,
            response: ReviewResponse,
        ) -> tokio::task::JoinHandle<ReviewRequestId> {
            tokio::spawn(async move {
                for _ in 0..200 {
                    let pending = manager.list_pending(None, Some(1)).await.unwrap();
                    if let Some(review) = pending.first() {
                        assert_eq!(review.node_id.as_deref(), Some("tool:sensitive_action"));
                        manager
                            .resolve_review(&review.id, response, "tester".to_string())
                            .await
                            .unwrap();
                        return review.id.clone();
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("expected a pending tool review");
            })
        }

        #[tokio::test]
        async fn execute_with_review_requests_approval_for_confirmation_tool_and_forwards_context()
        {
            let manager = review_manager();
            let handler = Arc::new(ToolReviewHandler::new(manager.clone()));
            let mut registry = SimpleToolRegistry::new().with_review_manager(handler.clone());
            let tool = ConfirmationTool::new();
            registry.register(tool.clone().into_dynamic()).unwrap();

            let resolver = resolve_pending_review(
                manager,
                ReviewResponse::Approved {
                    comment: Some("approved".to_string()),
                },
            );

            let tool_ctx = ToolContext::new()
                .with_tenant("tenant-1")
                .with_tool_call("call-42")
                .with_permission("data:write");
            let input =
                ToolInput::from_json(json!({"target": "row-7"})).with_context(tool_ctx.clone());
            let result = registry
                .execute_with_review(
                    "sensitive_action",
                    input,
                    &AgentContext::new("test"),
                    "exec-1",
                )
                .await
                .unwrap();
            resolver.await.unwrap();

            assert_eq!(result["executed"], true);
            assert_eq!(result["target"], "row-7");
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            let seen = tool.seen_context.lock().unwrap().clone().unwrap();
            assert_eq!(seen.tenant_id.as_deref(), Some("tenant-1"));
            assert_eq!(seen.tool_call_id.as_deref(), Some("call-42"));
            let input_seen = tool.seen_input_context.lock().unwrap().clone().unwrap();
            assert_eq!(input_seen.tool_call_id.as_deref(), Some("call-42"));
        }

        #[tokio::test]
        async fn execute_with_review_blocks_rejected_tool_call() {
            let manager = review_manager();
            let handler = Arc::new(ToolReviewHandler::new(manager.clone()));
            let mut registry = SimpleToolRegistry::new().with_review_manager(handler);
            let tool = ConfirmationTool::new();
            registry.register(tool.clone().into_dynamic()).unwrap();

            let resolver = resolve_pending_review(
                manager,
                ReviewResponse::Rejected {
                    reason: "unsafe write".to_string(),
                    comment: None,
                },
            );

            let err = registry
                .execute_with_review(
                    "sensitive_action",
                    ToolInput::from_json(json!({"target": "row-7"})),
                    &AgentContext::new("test"),
                    "exec-2",
                )
                .await
                .unwrap_err();
            resolver.await.unwrap();
            assert!(
                err.to_string().contains("unsafe write"),
                "unexpected error: {err}"
            );
            assert_eq!(tool.calls.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn execute_with_review_skips_review_for_non_confirmation_tool() {
            let manager = review_manager();
            let handler = Arc::new(ToolReviewHandler::new(manager.clone()));
            let mut registry = SimpleToolRegistry::new().with_review_manager(handler);
            registry.register(EchoTool.into_dynamic()).unwrap();

            let result = registry
                .execute_with_review(
                    "echo",
                    ToolInput::from_json(json!({"message": "no review"})),
                    &AgentContext::new("test"),
                    "exec-3",
                )
                .await
                .unwrap();
            assert_eq!(result.as_str(), Some("no review"));
            assert!(
                manager
                    .list_pending(None, Some(10))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }

        #[tokio::test]
        async fn execute_with_review_without_context_keeps_legacy_execute_path() {
            let manager = review_manager();
            let handler = Arc::new(ToolReviewHandler::new(manager.clone()));
            let mut registry = SimpleToolRegistry::new().with_review_manager(handler);
            let tool = ConfirmationTool::new();
            registry.register(tool.clone().into_dynamic()).unwrap();

            let resolver =
                resolve_pending_review(manager, ReviewResponse::Approved { comment: None });
            let result = registry
                .execute_with_review(
                    "sensitive_action",
                    ToolInput::from_json(json!({"target": "row-8"})),
                    &AgentContext::new("test"),
                    "exec-4",
                )
                .await
                .unwrap();
            resolver.await.unwrap();
            assert_eq!(result["via"], "legacy");
            assert_eq!(tool.calls.load(Ordering::SeqCst), 1);
            assert!(tool.seen_context.lock().unwrap().is_none());
        }
    }
}
