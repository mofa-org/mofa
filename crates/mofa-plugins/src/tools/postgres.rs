//! PostgreSQL tool adapters backed by the kernel [`SqlExecutor`] contract.
//!
//! The plugin layer depends only on `mofa-kernel`, so the tools never open
//! database connections themselves. They accept an injected
//! [`SqlExecutor`] (the foundation `PostgresDataSourceService` in production,
//! or a mock in tests) and enforce tenant scoping, permissions, row limits,
//! deadlines and idempotency keys from [`ToolContext`].

use super::*;
use mofa_kernel::agent::components::governance::ToolContext;
use mofa_kernel::agent::error::AgentError;
use mofa_kernel::data::{
    DataError, SqlBatchRequest, SqlExecutor, SqlMode, SqlRequest, SqlResult, SqlStatement,
    TableInfo,
};
use mofa_kernel::plugin::PluginError;
use serde_json::{Value, json};
use std::sync::Arc;
use uuid::Uuid;

/// Name of the read-only query tool.
pub const POSTGRES_QUERY_TOOL: &str = "postgres_query";
/// Name of the write/execute tool.
pub const POSTGRES_EXECUTE_TOOL: &str = "postgres_execute";
/// Name of the schema introspection tool.
pub const POSTGRES_SCHEMA_TOOL: &str = "postgres_schema";

/// Permission required by read-only database tools.
pub const DATA_READ_PERMISSION: &str = "data:read";
/// Permission required by database write tools.
pub const DATA_WRITE_PERMISSION: &str = "data:write";

/// Default maximum rows returned by [`PostgresQueryTool`].
pub const DEFAULT_MAX_ROWS: u32 = 100;
/// Hard upper bound for row limits.
pub const HARD_MAX_ROWS: u32 = 1_000;
/// Default statement timeout in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Hard upper bound for statement timeouts.
pub const HARD_MAX_TIMEOUT_MS: u64 = 120_000;

/// Limits applied to PostgreSQL tool requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PostgresToolLimits {
    /// Maximum rows returned when the caller does not specify `max_rows`.
    pub default_max_rows: u32,
    /// Hard cap for requested `max_rows`.
    pub max_rows: u32,
    /// Timeout used when neither arguments nor context carry a deadline.
    pub default_timeout_ms: u64,
    /// Hard cap for requested timeouts.
    pub max_timeout_ms: u64,
}

impl Default for PostgresToolLimits {
    fn default() -> Self {
        Self {
            default_max_rows: DEFAULT_MAX_ROWS,
            max_rows: HARD_MAX_ROWS,
            default_timeout_ms: DEFAULT_TIMEOUT_MS,
            max_timeout_ms: HARD_MAX_TIMEOUT_MS,
        }
    }
}

impl PostgresToolLimits {
    fn validate(&self) -> PluginResult<()> {
        if self.default_max_rows == 0
            || self.max_rows == 0
            || self.default_max_rows > self.max_rows
            || self.default_timeout_ms == 0
            || self.max_timeout_ms == 0
            || self.default_timeout_ms > self.max_timeout_ms
        {
            return Err(PluginError::ConfigError(
                "invalid PostgreSQL tool limits: positive defaults must not exceed hard caps"
                    .to_string(),
            ));
        }
        Ok(())
    }

    fn resolve_max_rows(&self, arguments: &Value) -> PluginResult<u32> {
        let requested = match arguments.get("max_rows") {
            None | Some(Value::Null) => self.default_max_rows,
            Some(value) => {
                let rows = value.as_u64().ok_or_else(|| {
                    PluginError::ExecutionFailed("max_rows must be a positive integer".to_string())
                })?;
                let rows = u32::try_from(rows).unwrap_or(u32::MAX);
                if rows == 0 {
                    return Err(PluginError::ExecutionFailed(
                        "max_rows must be greater than zero".to_string(),
                    ));
                }
                rows
            }
        };
        Ok(requested.min(self.max_rows))
    }

    fn resolve_timeout_ms(
        &self,
        arguments: &Value,
        ctx: &ToolContext,
    ) -> PluginResult<Option<u64>> {
        let requested = match arguments.get("timeout_ms") {
            None | Some(Value::Null) => self.default_timeout_ms,
            Some(value) => {
                let timeout = value.as_u64().ok_or_else(|| {
                    PluginError::ExecutionFailed(
                        "timeout_ms must be a positive integer".to_string(),
                    )
                })?;
                if timeout == 0 {
                    return Err(PluginError::ExecutionFailed(
                        "timeout_ms must be greater than zero".to_string(),
                    ));
                }
                timeout
            }
        };
        let mut effective = requested.min(self.max_timeout_ms);
        if let Some(remaining) = ctx.remaining_time() {
            let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
            effective = effective.min(remaining_ms.max(1));
        }
        Ok(Some(effective))
    }
}

/// Shared MCP-agnostic PostgreSQL tool adapter that injects a [`SqlExecutor`].
#[derive(Clone)]
pub struct PostgresToolAdapter {
    executor: Arc<dyn SqlExecutor>,
    limits: PostgresToolLimits,
}

impl PostgresToolAdapter {
    /// Create an adapter with default limits.
    pub fn new(executor: Arc<dyn SqlExecutor>) -> Self {
        Self {
            executor,
            limits: PostgresToolLimits::default(),
        }
    }

    /// Create an adapter with custom limits.
    pub fn with_limits(executor: Arc<dyn SqlExecutor>, limits: PostgresToolLimits) -> Self {
        Self { executor, limits }
    }

    /// Build the read-only query tool.
    pub fn query_tool(&self) -> PostgresQueryTool {
        PostgresQueryTool {
            executor: self.executor.clone(),
            limits: self.limits,
            definition: query_definition(),
        }
    }

    /// Build the write/execute tool.
    pub fn execute_tool(&self) -> PostgresExecuteTool {
        PostgresExecuteTool {
            executor: self.executor.clone(),
            limits: self.limits,
            definition: execute_definition(),
        }
    }

    /// Build the schema introspection tool.
    pub fn schema_tool(&self) -> PostgresSchemaTool {
        PostgresSchemaTool {
            executor: self.executor.clone(),
            definition: schema_definition(),
        }
    }

    /// Register all PostgreSQL tools (query, execute, schema) on a plugin.
    pub fn register_all(&self, plugin: &mut ToolPlugin) -> PluginResult<()> {
        self.limits.validate()?;
        plugin.register_tool(self.query_tool());
        plugin.register_tool(self.execute_tool());
        plugin.register_tool(self.schema_tool());
        Ok(())
    }

    /// Register only read-only tools (query and schema) on a plugin.
    pub fn register_read_only(&self, plugin: &mut ToolPlugin) -> PluginResult<()> {
        self.limits.validate()?;
        plugin.register_tool(self.query_tool());
        plugin.register_tool(self.schema_tool());
        Ok(())
    }

    /// Register all PostgreSQL tools using default limits.
    pub fn register_tools(
        plugin: &mut ToolPlugin,
        executor: Arc<dyn SqlExecutor>,
    ) -> PluginResult<()> {
        Self::new(executor).register_all(plugin)
    }
}

fn query_definition() -> ToolDefinition {
    ToolDefinition {
        name: POSTGRES_QUERY_TOOL.to_string(),
        description: "Run a read-only SQL query against a tenant-scoped PostgreSQL data source. Use $1, $2, ... placeholders for parameters.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "data_source_id": {
                    "type": "string",
                    "description": "UUID of the tenant-scoped data source"
                },
                "query": {
                    "type": "string",
                    "description": "Read-only SQL statement with optional positional placeholders"
                },
                "params": {
                    "type": "array",
                    "items": {},
                    "description": "Positional parameter values"
                },
                "max_rows": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Maximum rows to return (clamped to the configured cap)"
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Statement timeout in milliseconds"
                }
            },
            "required": ["data_source_id", "query"],
            "additionalProperties": false
        }),
        requires_confirmation: false,
    }
}

fn execute_definition() -> ToolDefinition {
    ToolDefinition {
        name: POSTGRES_EXECUTE_TOOL.to_string(),
        description: "Execute a write SQL statement against a tenant-scoped PostgreSQL data source. The idempotency key is taken from the execution context.".to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "data_source_id": {
                    "type": "string",
                    "description": "UUID of the tenant-scoped data source"
                },
                "query": {
                    "type": "string",
                    "description": "Write SQL statement with optional positional placeholders"
                },
                "params": {
                    "type": "array",
                    "items": {},
                    "description": "Positional parameter values"
                },
                "timeout_ms": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Statement timeout in milliseconds"
                }
            },
            "required": ["data_source_id", "query"],
            "additionalProperties": false
        }),
        requires_confirmation: true,
    }
}

fn schema_definition() -> ToolDefinition {
    ToolDefinition {
        name: POSTGRES_SCHEMA_TOOL.to_string(),
        description: "Introspect tables and columns of a tenant-scoped PostgreSQL data source."
            .to_string(),
        parameters: json!({
            "type": "object",
            "properties": {
                "data_source_id": {
                    "type": "string",
                    "description": "UUID of the tenant-scoped data source"
                }
            },
            "required": ["data_source_id"],
            "additionalProperties": false
        }),
        requires_confirmation: false,
    }
}

fn map_agent_error(error: AgentError) -> PluginError {
    PluginError::ExecutionFailed(error.to_string())
}

fn map_data_error(error: DataError) -> PluginError {
    PluginError::ExecutionFailed(error.to_string())
}

fn context_tenant(ctx: &ToolContext, permissions: &[&str]) -> PluginResult<Uuid> {
    ctx.check_active().map_err(map_agent_error)?;
    ctx.check_permissions(permissions)
        .map_err(map_agent_error)?;
    let raw = ctx.tenant_id.as_deref().ok_or_else(|| {
        PluginError::ExecutionFailed(
            "ToolContext.tenant_id is required for tenant-scoped SQL tools".to_string(),
        )
    })?;
    Uuid::parse_str(raw).map_err(|_| {
        PluginError::ExecutionFailed("ToolContext.tenant_id must be a UUID".to_string())
    })
}

fn parse_data_source_id(arguments: &Value) -> PluginResult<Uuid> {
    let raw = arguments
        .get("data_source_id")
        .and_then(Value::as_str)
        .ok_or_else(|| PluginError::ExecutionFailed("data_source_id is required".to_string()))?;
    Uuid::parse_str(raw)
        .map_err(|_| PluginError::ExecutionFailed("data_source_id must be a UUID".to_string()))
}

fn parse_statement(arguments: &Value) -> PluginResult<SqlStatement> {
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|query| !query.is_empty())
        .ok_or_else(|| PluginError::ExecutionFailed("query is required".to_string()))?;
    if arguments
        .get("idempotency_key")
        .is_some_and(|value| !value.is_null())
    {
        return Err(PluginError::ExecutionFailed(
            "idempotency_key must be supplied through ToolContext, not tool arguments".to_string(),
        ));
    }
    let params = match arguments.get("params") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => {
            return Err(PluginError::ExecutionFailed(
                "params must be an array".to_string(),
            ));
        }
    };
    Ok(SqlStatement {
        query: query.to_string(),
        params,
    })
}

fn require_context_message(tool_name: &str) -> String {
    format!(
        "tool '{}' requires a ToolContext with tenant_id and permissions; call it through ToolPlugin::call_tool_with_context",
        tool_name
    )
}

/// Read-only PostgreSQL query tool.
pub struct PostgresQueryTool {
    executor: Arc<dyn SqlExecutor>,
    limits: PostgresToolLimits,
    definition: ToolDefinition,
}

impl PostgresQueryTool {
    /// Create a query tool with default limits.
    pub fn new(executor: Arc<dyn SqlExecutor>) -> Self {
        Self {
            executor,
            limits: PostgresToolLimits::default(),
            definition: query_definition(),
        }
    }

    /// Create a query tool with custom limits.
    pub fn with_limits(executor: Arc<dyn SqlExecutor>, limits: PostgresToolLimits) -> Self {
        Self {
            executor,
            limits,
            definition: query_definition(),
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for PostgresQueryTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    fn required_permissions(&self) -> Vec<String> {
        vec![DATA_READ_PERMISSION.to_string()]
    }

    async fn execute(&self, _arguments: Value) -> PluginResult<Value> {
        Err(PluginError::ExecutionFailed(require_context_message(
            POSTGRES_QUERY_TOOL,
        )))
    }

    async fn execute_with_context(
        &self,
        arguments: Value,
        ctx: &ToolContext,
    ) -> PluginResult<Value> {
        self.limits.validate()?;
        let tenant_id = context_tenant(ctx, &[DATA_READ_PERMISSION])?;
        let data_source_id = parse_data_source_id(&arguments)?;
        let statement = parse_statement(&arguments)?;
        let max_rows = self.limits.resolve_max_rows(&arguments)?;
        let timeout_ms = self.limits.resolve_timeout_ms(&arguments, ctx)?;

        let request = SqlRequest {
            tenant_id,
            data_source_id,
            statement,
            mode: SqlMode::Read,
            max_rows: Some(max_rows),
            timeout_ms,
            idempotency_key: None,
        };

        let result = self
            .executor
            .execute(request)
            .await
            .map_err(map_data_error)?;
        Ok(serde_json::to_value(result)?)
    }
}

/// Write/execute PostgreSQL tool.
pub struct PostgresExecuteTool {
    executor: Arc<dyn SqlExecutor>,
    limits: PostgresToolLimits,
    definition: ToolDefinition,
}

impl PostgresExecuteTool {
    /// Create an execute tool with default limits.
    pub fn new(executor: Arc<dyn SqlExecutor>) -> Self {
        Self {
            executor,
            limits: PostgresToolLimits::default(),
            definition: execute_definition(),
        }
    }

    /// Create an execute tool with custom limits.
    pub fn with_limits(executor: Arc<dyn SqlExecutor>, limits: PostgresToolLimits) -> Self {
        Self {
            executor,
            limits,
            definition: execute_definition(),
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for PostgresExecuteTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    fn required_permissions(&self) -> Vec<String> {
        vec![DATA_WRITE_PERMISSION.to_string()]
    }

    async fn execute(&self, _arguments: Value) -> PluginResult<Value> {
        Err(PluginError::ExecutionFailed(require_context_message(
            POSTGRES_EXECUTE_TOOL,
        )))
    }

    async fn execute_with_context(
        &self,
        arguments: Value,
        ctx: &ToolContext,
    ) -> PluginResult<Value> {
        self.limits.validate()?;
        let tenant_id = context_tenant(ctx, &[DATA_WRITE_PERMISSION])?;
        let data_source_id = parse_data_source_id(&arguments)?;
        let statement = parse_statement(&arguments)?;
        let timeout_ms = self.limits.resolve_timeout_ms(&arguments, ctx)?;

        let request = SqlRequest {
            tenant_id,
            data_source_id,
            statement,
            mode: SqlMode::Write,
            max_rows: None,
            timeout_ms,
            idempotency_key: ctx.idempotency_key.clone(),
        };

        let result = self
            .executor
            .execute(request)
            .await
            .map_err(map_data_error)?;
        Ok(serde_json::to_value(result)?)
    }
}

/// Schema introspection tool for PostgreSQL data sources.
pub struct PostgresSchemaTool {
    executor: Arc<dyn SqlExecutor>,
    definition: ToolDefinition,
}

impl PostgresSchemaTool {
    /// Create a schema tool.
    pub fn new(executor: Arc<dyn SqlExecutor>) -> Self {
        Self {
            executor,
            definition: schema_definition(),
        }
    }
}

#[async_trait::async_trait]
impl ToolExecutor for PostgresSchemaTool {
    fn definition(&self) -> &ToolDefinition {
        &self.definition
    }

    fn required_permissions(&self) -> Vec<String> {
        vec![DATA_READ_PERMISSION.to_string()]
    }

    async fn execute(&self, _arguments: Value) -> PluginResult<Value> {
        Err(PluginError::ExecutionFailed(require_context_message(
            POSTGRES_SCHEMA_TOOL,
        )))
    }

    async fn execute_with_context(
        &self,
        arguments: Value,
        ctx: &ToolContext,
    ) -> PluginResult<Value> {
        let tenant_id = context_tenant(ctx, &[DATA_READ_PERMISSION])?;
        let data_source_id = parse_data_source_id(&arguments)?;
        let tables: Vec<TableInfo> = self
            .executor
            .introspect_schema(tenant_id, data_source_id)
            .await
            .map_err(map_data_error)?;
        Ok(json!({ "tables": tables }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Duration as ChronoDuration, Utc};
    use mofa_kernel::agent::components::governance::{ToolApprovalStatus, ToolContext};
    use mofa_kernel::data::ColumnInfo;
    use parking_lot::Mutex;
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct MockSqlExecutor {
        requests: Mutex<Vec<SqlRequest>>,
        schema_calls: Mutex<Vec<(Uuid, Uuid)>>,
        result: Mutex<Option<SqlResult>>,
        error: Mutex<Option<String>>,
        tables: Mutex<Vec<TableInfo>>,
    }

    impl MockSqlExecutor {
        fn requests(&self) -> Vec<SqlRequest> {
            self.requests.lock().clone()
        }

        fn schema_calls(&self) -> Vec<(Uuid, Uuid)> {
            self.schema_calls.lock().clone()
        }
    }

    #[async_trait::async_trait]
    impl SqlExecutor for MockSqlExecutor {
        async fn execute(&self, request: SqlRequest) -> mofa_kernel::data::DataResult<SqlResult> {
            self.requests.lock().push(request);
            if let Some(error) = self.error.lock().clone() {
                return Err(DataError::Timeout(error));
            }
            Ok(self.result.lock().clone().unwrap_or(SqlResult {
                columns: vec!["id".to_string()],
                rows: vec![serde_json::json!({"id": 1}).as_object().unwrap().clone()],
                row_count: 1,
                affected_rows: None,
                replayed: false,
            }))
        }

        async fn execute_batch(
            &self,
            _request: SqlBatchRequest,
        ) -> mofa_kernel::data::DataResult<Vec<SqlResult>> {
            Err(DataError::Unsupported("not used in tests".to_string()))
        }

        async fn introspect_schema(
            &self,
            tenant_id: Uuid,
            data_source_id: Uuid,
        ) -> mofa_kernel::data::DataResult<Vec<TableInfo>> {
            self.schema_calls.lock().push((tenant_id, data_source_id));
            Ok(self.tables.lock().clone())
        }
    }

    fn tenant() -> Uuid {
        Uuid::now_v7()
    }

    fn data_source() -> Uuid {
        Uuid::now_v7()
    }

    fn readable_context(tenant_id: Uuid) -> ToolContext {
        ToolContext::new()
            .with_tenant(tenant_id.to_string())
            .with_permission(DATA_READ_PERMISSION)
    }

    #[tokio::test]
    async fn query_tool_maps_context_limits_and_forces_read_mode() {
        let executor = Arc::new(MockSqlExecutor::default());
        let tool = PostgresQueryTool::new(executor.clone());
        let tenant_id = tenant();
        let source_id = data_source();
        let ctx = readable_context(tenant_id).with_timeout(std::time::Duration::from_secs(5));

        let result = tool
            .execute_with_context(
                json!({
                    "data_source_id": source_id.to_string(),
                    "query": "SELECT * FROM orders WHERE id = $1",
                    "params": [42],
                    "max_rows": 50,
                    "timeout_ms": 10_000
                }),
                &ctx,
            )
            .await
            .unwrap();

        assert_eq!(result["row_count"], 1);
        assert_eq!(tool.required_permissions(), vec![DATA_READ_PERMISSION]);
        assert!(!tool.requires_confirmation());

        let requests = executor.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.tenant_id, tenant_id);
        assert_eq!(request.data_source_id, source_id);
        assert_eq!(request.mode, SqlMode::Read);
        assert_eq!(
            request.statement.query,
            "SELECT * FROM orders WHERE id = $1"
        );
        assert_eq!(request.statement.params, vec![json!(42)]);
        assert_eq!(request.max_rows, Some(50));
        let timeout = request.timeout_ms.unwrap();
        assert!(timeout <= 5_000, "timeout {timeout} should honor deadline");
        assert!(timeout >= 1);
        assert_eq!(request.idempotency_key, None);
    }

    #[tokio::test]
    async fn query_tool_clamps_rows_and_timeout_and_requires_context() {
        let executor = Arc::new(MockSqlExecutor::default());
        let tool = PostgresQueryTool::with_limits(
            executor.clone(),
            PostgresToolLimits {
                default_max_rows: 20,
                max_rows: 200,
                default_timeout_ms: 1_000,
                max_timeout_ms: 5_000,
            },
        );
        let tenant_id = tenant();
        let source_id = data_source();
        let ctx = readable_context(tenant_id);

        tool.execute_with_context(
            json!({
                "data_source_id": source_id.to_string(),
                "query": "SELECT 1",
                "max_rows": 99_999,
                "timeout_ms": 99_999
            }),
            &ctx,
        )
        .await
        .unwrap();
        let request = executor.requests().pop().unwrap();
        assert_eq!(request.max_rows, Some(200));
        assert_eq!(request.timeout_ms, Some(5_000));

        // Defaults apply when arguments omit optional limits.
        tool.execute_with_context(
            json!({ "data_source_id": source_id.to_string(), "query": "SELECT 2" }),
            &ctx,
        )
        .await
        .unwrap();
        let request = executor.requests().pop().unwrap();
        assert_eq!(request.max_rows, Some(20));
        assert_eq!(request.timeout_ms, Some(1_000));

        // Permission and tenant checks.
        let no_permission = ToolContext::new().with_tenant(tenant_id.to_string());
        let err = tool
            .execute_with_context(
                json!({ "data_source_id": source_id.to_string(), "query": "SELECT 3" }),
                &no_permission,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("data:read"),
            "unexpected error: {err}"
        );

        let no_tenant = ToolContext::new().with_permission(DATA_READ_PERMISSION);
        let err = tool
            .execute_with_context(
                json!({ "data_source_id": source_id.to_string(), "query": "SELECT 3" }),
                &no_tenant,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("tenant_id"),
            "unexpected error: {err}"
        );

        // Legacy execute without context fails clearly.
        let err = tool.execute(json!({})).await.unwrap_err();
        assert!(err.to_string().contains("ToolContext"));
    }

    #[tokio::test]
    async fn execute_tool_uses_write_mode_context_idempotency_and_requires_confirmation() {
        let executor = Arc::new(MockSqlExecutor::default());
        executor.result.lock().replace(SqlResult {
            columns: Vec::new(),
            rows: Vec::new(),
            row_count: 0,
            affected_rows: Some(3),
            replayed: false,
        });
        let tool = PostgresExecuteTool::new(executor.clone());
        let tenant_id = tenant();
        let source_id = data_source();
        let ctx = readable_context(tenant_id)
            .with_permission(DATA_WRITE_PERMISSION)
            .with_idempotency_key("write-order-1");

        assert_eq!(tool.required_permissions(), vec![DATA_WRITE_PERMISSION]);
        assert!(tool.requires_confirmation());

        let result = tool
            .execute_with_context(
                json!({
                    "data_source_id": source_id.to_string(),
                    "query": "UPDATE orders SET status = $1 WHERE id = $2",
                    "params": ["done", 7]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result["affected_rows"], 3);

        let request = executor.requests().pop().unwrap();
        assert_eq!(request.tenant_id, tenant_id);
        assert_eq!(request.data_source_id, source_id);
        assert_eq!(request.mode, SqlMode::Write);
        assert_eq!(request.idempotency_key.as_deref(), Some("write-order-1"));
        assert_eq!(request.max_rows, None);
        assert_eq!(request.timeout_ms, Some(DEFAULT_TIMEOUT_MS));

        // Arguments cannot forge the idempotency key; context is authoritative.
        let err = tool
            .execute_with_context(
                json!({
                    "data_source_id": source_id.to_string(),
                    "query": "DELETE FROM orders WHERE id = 1",
                    "idempotency_key": "forged"
                }),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("ToolContext"));

        // Write permission is required even for callers with read access.
        let read_only = readable_context(tenant_id);
        let err = tool
            .execute_with_context(
                json!({
                    "data_source_id": source_id.to_string(),
                    "query": "DELETE FROM orders WHERE id = 1"
                }),
                &read_only,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("data:write"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn schema_tool_introspects_tenant_scoped_source() {
        let executor = Arc::new(MockSqlExecutor::default());
        executor.tables.lock().push(TableInfo {
            schema: "public".to_string(),
            name: "orders".to_string(),
            columns: vec![ColumnInfo {
                name: "id".to_string(),
                data_type: "uuid".to_string(),
                nullable: false,
            }],
        });
        let tool = PostgresSchemaTool::new(executor.clone());
        let tenant_id = tenant();
        let source_id = data_source();

        let result = tool
            .execute_with_context(
                json!({ "data_source_id": source_id.to_string() }),
                &readable_context(tenant_id),
            )
            .await
            .unwrap();
        assert_eq!(result["tables"][0]["name"], "orders");
        assert_eq!(result["tables"][0]["columns"][0]["name"], "id");
        assert_eq!(executor.schema_calls(), vec![(tenant_id, source_id)]);
        assert_eq!(tool.required_permissions(), vec![DATA_READ_PERMISSION]);
    }

    #[tokio::test]
    async fn data_error_maps_to_plugin_error_and_context_guards_apply() {
        let executor = Arc::new(MockSqlExecutor::default());
        executor
            .error
            .lock()
            .replace("statement timeout".to_string());
        let tool = PostgresQueryTool::new(executor.clone());
        let tenant_id = tenant();
        let source_id = data_source();
        let args = json!({
            "data_source_id": source_id.to_string(),
            "query": "SELECT 1"
        });

        let err = tool
            .execute_with_context(args.clone(), &readable_context(tenant_id))
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );

        // Expired deadline is rejected before touching the executor.
        let expired =
            readable_context(tenant_id).with_deadline(Utc::now() - ChronoDuration::seconds(1));
        let before = executor.requests().len();
        let err = tool
            .execute_with_context(args.clone(), &expired)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out") || err.to_string().contains("Timeout"));
        assert_eq!(executor.requests().len(), before);

        // Cancelled context is rejected before touching the executor.
        let token = CancellationToken::new();
        token.cancel();
        let cancelled = readable_context(tenant_id).with_cancellation_token(token);
        let err = tool
            .execute_with_context(args, &cancelled)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("interrupt") || err.to_string().contains("cancel"));
        assert_eq!(executor.requests().len(), before);
    }

    #[tokio::test]
    async fn adapter_registers_all_or_read_only_tools() {
        let executor = Arc::new(MockSqlExecutor::default());
        let adapter = PostgresToolAdapter::new(executor.clone());
        let mut plugin = ToolPlugin::new("postgres-tools");
        adapter.register_all(&mut plugin).unwrap();
        let names: Vec<String> = plugin.list_tools().into_iter().map(|t| t.name).collect();
        assert!(names.contains(&POSTGRES_QUERY_TOOL.to_string()));
        assert!(names.contains(&POSTGRES_EXECUTE_TOOL.to_string()));
        assert!(names.contains(&POSTGRES_SCHEMA_TOOL.to_string()));

        let mut read_only = ToolPlugin::new("postgres-readonly");
        adapter.register_read_only(&mut read_only).unwrap();
        let names: Vec<String> = read_only.list_tools().into_iter().map(|t| t.name).collect();
        assert!(names.contains(&POSTGRES_QUERY_TOOL.to_string()));
        assert!(names.contains(&POSTGRES_SCHEMA_TOOL.to_string()));
        assert!(!names.contains(&POSTGRES_EXECUTE_TOOL.to_string()));

        // A context without permissions still fails through the plugin path.
        let ctx = ToolContext::new()
            .with_tenant(tenant().to_string())
            .with_approval_status(ToolApprovalStatus::NotRequired);
        let mut plugin = ToolPlugin::new("postgres-plugin");
        adapter.register_all(&mut plugin).unwrap();
        let err = plugin
            .call_tool_with_context(
                ToolCall {
                    name: POSTGRES_QUERY_TOOL.to_string(),
                    arguments: json!({
                        "data_source_id": data_source().to_string(),
                        "query": "SELECT 1"
                    }),
                    call_id: "call-1".to_string(),
                },
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("data:read"),
            "unexpected error: {err}"
        );
    }
}
