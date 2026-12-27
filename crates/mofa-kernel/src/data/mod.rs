//! Tenant-scoped data source contracts and SQL execution types.
//!
//! Traits and plain data types live in the microkernel; PostgreSQL-backed
//! stores, credential resolution and SQL executors live in `mofa-foundation`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

/// Errors produced by data source management and SQL execution.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum DataError {
    /// Data source, credential or idempotency record not found.
    #[error("not found: {0}")]
    NotFound(String),
    /// Invalid request or data source configuration.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// Caller does not own or may not access the resource.
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Credential reference could not be resolved.
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// Write attempted on a read-only data source or through a read request.
    #[error("read-only data source: {0}")]
    ReadOnly(String),
    /// Query execution failed.
    #[error("query failed: {0}")]
    QueryFailed(String),
    /// Query exceeded its timeout.
    #[error("query timed out: {0}")]
    Timeout(String),
    /// Conflicting idempotency key or duplicate data source.
    #[error("conflict: {0}")]
    Conflict(String),
    /// Feature or backend not supported.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Persistence backend failure.
    #[error("storage error: {0}")]
    Storage(String),
}

/// Result alias for data source operations.
pub type DataResult<T> = Result<T, DataError>;

/// Supported database engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DataSourceKind {
    /// PostgreSQL (default and fully supported backend).
    #[default]
    Postgres,
    /// MySQL/MariaDB.
    MySql,
    /// SQLite file.
    Sqlite,
}

impl DataSourceKind {
    /// Stable string used for persistence.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
            Self::Sqlite => "sqlite",
        }
    }

    /// Parse a persisted value.
    pub fn parse(value: &str) -> DataResult<Self> {
        match value {
            "postgres" => Ok(Self::Postgres),
            "mysql" => Ok(Self::MySql),
            "sqlite" => Ok(Self::Sqlite),
            other => Err(DataError::Storage(format!(
                "unknown data source kind: {other}"
            ))),
        }
    }
}

/// Configuration of a tenant-scoped database connection.
///
/// The record stores only a credential *reference* (for example
/// `env:CRM_DB_PASSWORD`); plaintext passwords are never persisted or
/// serialized.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataSourceRecord {
    /// Unique data source ID.
    pub id: Uuid,
    /// Owning tenant.
    pub tenant_id: Uuid,
    /// Unique name within the tenant.
    pub name: String,
    /// Database engine.
    pub kind: DataSourceKind,
    /// Database host (or file path for SQLite).
    pub host: String,
    /// Database port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Database user.
    pub username: String,
    /// Reference to a secret containing the password, e.g. `env:CRM_DB_PASSWORD`.
    pub credential_ref: String,
    /// Optional PostgreSQL SSL mode.
    pub ssl_mode: Option<String>,
    /// Maximum connections in the cached pool.
    pub max_connections: u32,
    /// Default server-side/query timeout in milliseconds.
    pub statement_timeout_ms: u64,
    /// Maximum rows returned for read queries.
    pub max_rows: u32,
    /// Whether write statements are allowed.
    pub allow_write: bool,
    /// Whether the data source can be used.
    pub enabled: bool,
    /// Creation timestamp.
    pub created_at: DateTime<Utc>,
    /// Last update timestamp.
    pub updated_at: DateTime<Utc>,
}

/// Read/write mode of a SQL request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum SqlMode {
    /// Read-only query.
    #[default]
    Read,
    /// Write statement.
    Write,
}

/// A SQL statement with positional (`$1`, `$2`, ...) JSON parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlStatement {
    /// SQL text with at most one statement.
    pub query: String,
    /// Positional parameter values.
    #[serde(default)]
    pub params: Vec<Value>,
}

/// SQL execution request scoped to a tenant.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlRequest {
    /// Tenant requesting execution.
    pub tenant_id: Uuid,
    /// Target data source ID.
    pub data_source_id: Uuid,
    /// SQL statement and parameters.
    pub statement: SqlStatement,
    /// Requested mode.
    #[serde(default)]
    pub mode: SqlMode,
    /// Optional row cap override.
    #[serde(default)]
    pub max_rows: Option<u32>,
    /// Optional timeout override in milliseconds.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// Optional idempotency key for write statements.
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// Batch SQL execution request.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlBatchRequest {
    /// Tenant requesting execution.
    pub tenant_id: Uuid,
    /// Target data source ID.
    pub data_source_id: Uuid,
    /// Statements executed in order.
    pub statements: Vec<SqlStatement>,
    /// Requested mode.
    #[serde(default)]
    pub mode: SqlMode,
    /// Run all statements in one transaction.
    #[serde(default = "default_true")]
    pub transactional: bool,
    /// Optional timeout per statement.
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

fn default_true() -> bool {
    true
}

/// Result of a read or write statement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlResult {
    /// Column names in result order (empty for writes).
    #[serde(default)]
    pub columns: Vec<String>,
    /// Result rows for reads.
    #[serde(default)]
    pub rows: Vec<serde_json::Map<String, Value>>,
    /// Number of returned rows.
    pub row_count: u64,
    /// Affected rows for writes.
    #[serde(default)]
    pub affected_rows: Option<u64>,
    /// Whether this result came from an idempotency replay.
    #[serde(default)]
    pub replayed: bool,
}

/// Column metadata for schema introspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnInfo {
    /// Column name.
    pub name: String,
    /// Database data type.
    pub data_type: String,
    /// Whether the column is nullable.
    pub nullable: bool,
}

/// Table metadata for schema introspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableInfo {
    /// Schema name.
    pub schema: String,
    /// Table name.
    pub name: String,
    /// Columns in ordinal order.
    pub columns: Vec<ColumnInfo>,
}

/// Resolves credential references at connection time.
#[async_trait]
pub trait SecretResolver: Send + Sync {
    /// Resolve a reference (e.g. `env:CRM_DB_PASSWORD`) to its plaintext secret.
    async fn resolve(&self, reference: &str) -> DataResult<String>;
}

/// Persistence contract for data sources and SQL write idempotency.
#[async_trait]
pub trait DataSourceStore: Send + Sync {
    /// Insert a data source.
    async fn create_data_source(&self, record: &DataSourceRecord) -> DataResult<()>;
    /// Fetch a data source scoped to a tenant.
    async fn get_data_source(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<Option<DataSourceRecord>>;
    /// List data sources of a tenant.
    async fn list_data_sources(&self, tenant_id: Uuid) -> DataResult<Vec<DataSourceRecord>>;
    /// Update a data source.
    async fn update_data_source(&self, record: &DataSourceRecord) -> DataResult<()>;
    /// Delete a data source.
    async fn delete_data_source(&self, tenant_id: Uuid, data_source_id: Uuid) -> DataResult<bool>;

    /// Look up a recorded write result by tenant-scoped idempotency key.
    async fn get_write_result(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
    ) -> DataResult<Option<SqlResult>>;
    /// Record a write result. Returns `false` when the key already exists.
    async fn record_write_result(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
        data_source_id: Uuid,
        result: &SqlResult,
    ) -> DataResult<bool>;
}

/// SQL execution contract implemented by a tenant-aware data source service.
#[async_trait]
pub trait SqlExecutor: Send + Sync {
    /// Execute a single statement.
    async fn execute(&self, request: SqlRequest) -> DataResult<SqlResult>;
    /// Execute a batch of statements.
    async fn execute_batch(&self, request: SqlBatchRequest) -> DataResult<Vec<SqlResult>>;
    /// Introspect tables and columns of a data source.
    async fn introspect_schema(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<Vec<TableInfo>>;
}
