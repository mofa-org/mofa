//! LLM tool executor adapters for the SDK.

use mofa_foundation::llm::{LLMError, LLMResult, Tool, ToolExecutor};
use mofa_kernel::agent::components::governance::ToolContext;
use mofa_plugins::{ToolCall, ToolDefinition, ToolPlugin};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Adapter that exposes a ToolPlugin as an LLM ToolExecutor.
///
/// This lets LLM agents discover tools directly from a ToolPlugin without
/// manually constructing tool definitions.
pub struct ToolPluginExecutor {
    tool_plugin: Arc<RwLock<ToolPlugin>>,
    cached_tools: Arc<RwLock<Option<Vec<Tool>>>>,
}

impl ToolPluginExecutor {
    /// Create a new adapter from an owned ToolPlugin.
    pub fn new(tool_plugin: ToolPlugin) -> Self {
        Self {
            tool_plugin: Arc::new(RwLock::new(tool_plugin)),
            cached_tools: Arc::new(RwLock::new(None)),
        }
    }

    /// Create a new adapter from a shared ToolPlugin handle.
    pub fn with_shared(tool_plugin: Arc<RwLock<ToolPlugin>>) -> Self {
        Self {
            tool_plugin,
            cached_tools: Arc::new(RwLock::new(None)),
        }
    }

    /// Get the underlying ToolPlugin handle.
    pub fn tool_plugin(&self) -> Arc<RwLock<ToolPlugin>> {
        self.tool_plugin.clone()
    }

    /// Clear the cached tool list so it will be refreshed on next access.
    pub async fn invalidate_cache(&self) {
        let mut cache = self.cached_tools.write().await;
        *cache = None;
    }

    /// Refresh and return the latest tool list from the plugin.
    pub async fn refresh_tools(&self) -> LLMResult<Vec<Tool>> {
        let plugin = self.tool_plugin.read().await;
        let tools = plugin
            .list_tools()
            .into_iter()
            .map(|def| Self::definition_to_tool(&def))
            .collect::<Vec<_>>();

        let mut cache = self.cached_tools.write().await;
        *cache = Some(tools.clone());
        Ok(tools)
    }

    fn definition_to_tool(def: &ToolDefinition) -> Tool {
        Tool::function(&def.name, &def.description, def.parameters.clone())
    }
}

#[async_trait::async_trait]
impl ToolExecutor for ToolPluginExecutor {
    async fn execute(&self, name: &str, arguments: &str) -> LLMResult<String> {
        let args: serde_json::Value = serde_json::from_str(arguments)
            .map_err(|e| LLMError::Other(format!("Failed to parse arguments: {}", e)))?;

        let call = ToolCall {
            call_id: uuid::Uuid::now_v7().to_string(),
            name: name.to_string(),
            arguments: args,
        };

        let mut plugin = self.tool_plugin.write().await;
        let result = plugin
            .call_tool(call)
            .await
            .map_err(|e| LLMError::Other(format!("Tool execution failed: {}", e)))?;

        if result.success {
            serde_json::to_string(&result.result)
                .map_err(|e| LLMError::Other(format!("Failed to serialize result: {}", e)))
        } else {
            Err(LLMError::Other(
                result.error.unwrap_or_else(|| "Unknown error".to_string()),
            ))
        }
    }

    async fn execute_with_context(
        &self,
        name: &str,
        arguments: &str,
        ctx: &ToolContext,
    ) -> LLMResult<String> {
        let args: serde_json::Value = serde_json::from_str(arguments)
            .map_err(|e| LLMError::Other(format!("Failed to parse arguments: {}", e)))?;

        let call = ToolCall {
            call_id: ctx
                .tool_call_id
                .clone()
                .unwrap_or_else(|| uuid::Uuid::now_v7().to_string()),
            name: name.to_string(),
            arguments: args,
        };

        let mut plugin = self.tool_plugin.write().await;
        let result = plugin
            .call_tool_with_context(call, ctx)
            .await
            .map_err(|e| LLMError::Other(format!("Tool execution failed: {}", e)))?;

        if result.success {
            serde_json::to_string(&result.result)
                .map_err(|e| LLMError::Other(format!("Failed to serialize result: {}", e)))
        } else {
            Err(LLMError::Other(
                result.error.unwrap_or_else(|| "Unknown error".to_string()),
            ))
        }
    }

    async fn available_tools(&self) -> LLMResult<Vec<Tool>> {
        let cached = { self.cached_tools.read().await.clone() };
        if let Some(tools) = cached {
            return Ok(tools);
        }

        self.refresh_tools().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mofa_kernel::plugin::{PluginError, PluginResult};
    use mofa_plugins::{ToolDefinition, ToolExecutor as PluginToolExecutor, ToolGovernor};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone)]
    struct ContextPluginTool {
        definition: ToolDefinition,
        legacy_calls: Arc<AtomicUsize>,
        context_calls: Arc<AtomicUsize>,
        seen: Arc<Mutex<Vec<ToolContext>>>,
    }

    impl ContextPluginTool {
        fn new() -> Self {
            Self {
                definition: ToolDefinition {
                    name: "context_tool".to_string(),
                    description: "Tool requiring governed context".to_string(),
                    parameters: serde_json::json!({
                        "type": "object",
                        "properties": { "x": { "type": "integer" } }
                    }),
                    requires_confirmation: false,
                },
                legacy_calls: Arc::new(AtomicUsize::new(0)),
                context_calls: Arc::new(AtomicUsize::new(0)),
                seen: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait::async_trait]
    impl PluginToolExecutor for ContextPluginTool {
        fn definition(&self) -> &ToolDefinition {
            &self.definition
        }

        fn required_permissions(&self) -> Vec<String> {
            vec!["data:write".to_string()]
        }

        async fn execute(&self, arguments: serde_json::Value) -> PluginResult<serde_json::Value> {
            self.legacy_calls.fetch_add(1, Ordering::SeqCst);
            Ok(serde_json::json!({ "path": "legacy", "arguments": arguments }))
        }

        async fn execute_with_context(
            &self,
            arguments: serde_json::Value,
            ctx: &ToolContext,
        ) -> PluginResult<serde_json::Value> {
            self.context_calls.fetch_add(1, Ordering::SeqCst);
            self.seen.lock().unwrap().push(ctx.clone());
            Ok(serde_json::json!({
                "path": "context",
                "arguments": arguments,
                "tenant_id": ctx.tenant_id,
                "tool_call_id": ctx.tool_call_id
            }))
        }
    }

    fn governed_adapter() -> (ToolPluginExecutor, ContextPluginTool) {
        let tool = ContextPluginTool::new();
        let mut plugin =
            ToolPlugin::new("sdk-governance").with_governor(Arc::new(ToolGovernor::in_memory()));
        plugin.register_tool(tool.clone());
        (ToolPluginExecutor::new(plugin), tool)
    }

    #[tokio::test]
    async fn legacy_execute_delegates_to_ungoverned_plugin_call() {
        let tool = ContextPluginTool::new();
        let mut plugin = ToolPlugin::new("sdk-legacy");
        plugin.register_tool(tool.clone());
        let executor = ToolPluginExecutor::new(plugin);

        let raw = executor
            .execute("context_tool", r#"{"x":1}"#)
            .await
            .expect("legacy execute should succeed");
        let result: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["path"], "legacy");
        assert_eq!(result["arguments"]["x"], 1);
        assert_eq!(tool.legacy_calls.load(Ordering::SeqCst), 1);
        assert_eq!(tool.context_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn execute_with_context_uses_governor_permissions_and_idempotency() {
        let (executor, tool) = governed_adapter();
        let ctx = ToolContext::new()
            .with_tenant("tenant-1")
            .with_user("user-1")
            .with_tool_call("call-7")
            .with_permission("data:write")
            .with_idempotency_key("write-once");

        let raw = executor
            .execute_with_context("context_tool", r#"{"x":2}"#, &ctx)
            .await
            .expect("governed call should succeed");
        let result: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(result["path"], "context");
        assert_eq!(result["tenant_id"], "tenant-1");
        assert_eq!(result["tool_call_id"], "call-7");
        assert_eq!(tool.legacy_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tool.context_calls.load(Ordering::SeqCst), 1);
        {
            let seen = tool.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].tenant_id.as_deref(), Some("tenant-1"));
            assert_eq!(seen[0].user_id.as_deref(), Some("user-1"));
            assert_eq!(seen[0].tool_call_id.as_deref(), Some("call-7"));
            assert_eq!(seen[0].idempotency_key.as_deref(), Some("write-once"));
        }

        // Same tenant + tool + idempotency key replays the cached result.
        let replayed = executor
            .execute_with_context("context_tool", r#"{"x":2}"#, &ctx)
            .await
            .expect("idempotent replay should succeed");
        let replay_value: serde_json::Value = serde_json::from_str(&replayed).unwrap();
        assert_eq!(replay_value["path"], "context");
        assert_eq!(tool.context_calls.load(Ordering::SeqCst), 1);

        // Missing permission is blocked by the governor before execution.
        let mut no_permission = ctx.clone();
        no_permission.permissions.clear();
        no_permission.idempotency_key = None;
        let err = executor
            .execute_with_context("context_tool", r#"{"x":3}"#, &no_permission)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("data:write"),
            "unexpected error: {err}"
        );
        assert_eq!(tool.context_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn execute_with_context_surfaces_plugin_failures() {
        struct DeniedTool(ToolDefinition);

        #[async_trait::async_trait]
        impl PluginToolExecutor for DeniedTool {
            fn definition(&self) -> &ToolDefinition {
                &self.0
            }

            async fn execute(&self, _: serde_json::Value) -> PluginResult<serde_json::Value> {
                Ok(serde_json::json!({}))
            }

            async fn execute_with_context(
                &self,
                _: serde_json::Value,
                _: &ToolContext,
            ) -> PluginResult<serde_json::Value> {
                Err(PluginError::ExecutionFailed("context rejected".to_string()))
            }
        }

        let mut plugin = ToolPlugin::new("sdk-denied");
        plugin.register_tool(DeniedTool(ToolDefinition {
            name: "denied".to_string(),
            description: "Always fails with context".to_string(),
            parameters: serde_json::json!({"type": "object"}),
            requires_confirmation: false,
        }));
        let executor = ToolPluginExecutor::new(plugin);
        let err = executor
            .execute_with_context("denied", "{}", &ToolContext::new())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("context rejected"),
            "unexpected error: {err}"
        );
    }
}
