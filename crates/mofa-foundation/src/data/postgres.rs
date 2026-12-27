//! PostgreSQL-backed data source store and SQL executor.

use async_trait::async_trait;
use chrono::{DateTime, NaiveDateTime, Utc};
use futures::TryStreamExt;
use mofa_kernel::data::{
    ColumnInfo, DataError, DataResult, DataSourceKind, DataSourceRecord, DataSourceStore,
    SecretResolver, SqlBatchRequest, SqlExecutor, SqlMode, SqlRequest, SqlResult, SqlStatement,
    TableInfo,
};
use serde_json::{Map, Value};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions, PgRow};
use sqlx::query::Query;
use sqlx::types::Json;
use sqlx::{Column, PgPool, Postgres, Row, TypeInfo};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use uuid::Uuid;

const MIGRATION_VERSION: &str = "0001_data_sources";
const MIGRATION_SQL: &str = include_str!("migrations/0001_data_sources.sql");
const MIGRATION_LOCK_KEY: i64 = 733199012;

/// PostgreSQL implementation of [`DataSourceStore`].
#[derive(Debug, Clone)]
pub struct PostgresDataSourceStore {
    pool: PgPool,
}

impl PostgresDataSourceStore {
    /// Connect from a PostgreSQL URL.
    pub async fn connect(url: &str) -> DataResult<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Connect scoped to an isolated schema.
    pub async fn connect_with_schema(url: &str, schema: &str) -> DataResult<Self> {
        if !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(DataError::InvalidInput(
                "schema name must contain only ASCII letters, digits and underscores".to_string(),
            ));
        }
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect(url)
            .await
            .map_err(map_db)?;
        sqlx::query(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
            .execute(&admin)
            .await
            .map_err(map_db)?;
        admin.close().await;
        let options = url
            .parse::<PgConnectOptions>()
            .map_err(|e| DataError::InvalidInput(format!("invalid database URL: {e}")))?
            .options([("search_path", schema)]);
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Apply data source migrations idempotently.
    pub async fn run_migrations(&self) -> DataResult<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS mofa_data_schema_migrations (
                version TEXT PRIMARY KEY,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        let mut tx = self.pool.begin().await.map_err(map_db)?;
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(MIGRATION_LOCK_KEY)
            .execute(&mut *tx)
            .await
            .map_err(map_db)?;
        let exists: Option<String> = sqlx::query_scalar(
            "SELECT version FROM mofa_data_schema_migrations WHERE version = $1",
        )
        .bind(MIGRATION_VERSION)
        .fetch_optional(&mut *tx)
        .await
        .map_err(map_db)?;
        if exists.is_none() {
            sqlx::raw_sql(MIGRATION_SQL)
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
            sqlx::query(
                "INSERT INTO mofa_data_schema_migrations (version, applied_at) VALUES ($1, $2)",
            )
            .bind(MIGRATION_VERSION)
            .bind(Utc::now())
            .execute(&mut *tx)
            .await
            .map_err(map_db)?;
        }
        tx.commit().await.map_err(map_db)?;
        Ok(())
    }

    /// Borrow the pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

fn map_db(err: sqlx::Error) -> DataError {
    if let sqlx::Error::Database(db) = &err {
        match db.code().as_deref() {
            Some("23505") => return DataError::Conflict(db.message().to_string()),
            Some("23503") | Some("23514") | Some("23502") | Some("22P02") => {
                return DataError::InvalidInput(db.message().to_string());
            }
            _ => {}
        }
    }
    DataError::Storage(err.to_string())
}

fn row_to_record(row: &PgRow) -> DataResult<DataSourceRecord> {
    let kind: String = row.try_get("kind").map_err(map_db)?;
    Ok(DataSourceRecord {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        kind: DataSourceKind::parse(&kind)?,
        host: row.try_get("host").map_err(map_db)?,
        port: row.try_get::<i32, _>("port").map_err(map_db)? as u16,
        database: row.try_get("database_name").map_err(map_db)?,
        username: row.try_get("username").map_err(map_db)?,
        credential_ref: row.try_get("credential_ref").map_err(map_db)?,
        ssl_mode: row.try_get("ssl_mode").map_err(map_db)?,
        max_connections: row.try_get::<i32, _>("max_connections").map_err(map_db)? as u32,
        statement_timeout_ms: row
            .try_get::<i64, _>("statement_timeout_ms")
            .map_err(map_db)? as u64,
        max_rows: row.try_get::<i32, _>("max_rows").map_err(map_db)? as u32,
        allow_write: row.try_get("allow_write").map_err(map_db)?,
        enabled: row.try_get("enabled").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

const RECORD_COLUMNS: &str = "id, tenant_id, name, kind, host, port, database_name, username, \
    credential_ref, ssl_mode, max_connections, statement_timeout_ms, max_rows, allow_write, \
    enabled, created_at, updated_at";

#[async_trait]
impl DataSourceStore for PostgresDataSourceStore {
    async fn create_data_source(&self, record: &DataSourceRecord) -> DataResult<()> {
        sqlx::query(
            "INSERT INTO mofa_data_sources
                (id, tenant_id, name, kind, host, port, database_name, username,
                 credential_ref, ssl_mode, max_connections, statement_timeout_ms, max_rows,
                 allow_write, enabled, created_at, updated_at)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17)",
        )
        .bind(record.id)
        .bind(record.tenant_id)
        .bind(&record.name)
        .bind(record.kind.as_str())
        .bind(&record.host)
        .bind(record.port as i32)
        .bind(&record.database)
        .bind(&record.username)
        .bind(&record.credential_ref)
        .bind(&record.ssl_mode)
        .bind(record.max_connections as i32)
        .bind(record.statement_timeout_ms as i64)
        .bind(record.max_rows as i32)
        .bind(record.allow_write)
        .bind(record.enabled)
        .bind(record.created_at)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_data_source(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<Option<DataSourceRecord>> {
        let row = sqlx::query(&format!(
            "SELECT {RECORD_COLUMNS} FROM mofa_data_sources WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant_id)
        .bind(data_source_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_record).transpose()
    }

    async fn list_data_sources(&self, tenant_id: Uuid) -> DataResult<Vec<DataSourceRecord>> {
        let rows = sqlx::query(&format!(
            "SELECT {RECORD_COLUMNS} FROM mofa_data_sources
             WHERE tenant_id = $1 ORDER BY created_at DESC, id"
        ))
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_record).collect()
    }

    async fn update_data_source(&self, record: &DataSourceRecord) -> DataResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_data_sources SET
                name = $3, kind = $4, host = $5, port = $6, database_name = $7,
                username = $8, credential_ref = $9, ssl_mode = $10, max_connections = $11,
                statement_timeout_ms = $12, max_rows = $13, allow_write = $14,
                enabled = $15, updated_at = $16
             WHERE tenant_id = $1 AND id = $2",
        )
        .bind(record.tenant_id)
        .bind(record.id)
        .bind(&record.name)
        .bind(record.kind.as_str())
        .bind(&record.host)
        .bind(record.port as i32)
        .bind(&record.database)
        .bind(&record.username)
        .bind(&record.credential_ref)
        .bind(&record.ssl_mode)
        .bind(record.max_connections as i32)
        .bind(record.statement_timeout_ms as i64)
        .bind(record.max_rows as i32)
        .bind(record.allow_write)
        .bind(record.enabled)
        .bind(record.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(DataError::NotFound(format!("data source {}", record.id)));
        }
        Ok(())
    }

    async fn delete_data_source(&self, tenant_id: Uuid, data_source_id: Uuid) -> DataResult<bool> {
        let result = sqlx::query("DELETE FROM mofa_data_sources WHERE tenant_id = $1 AND id = $2")
            .bind(tenant_id)
            .bind(data_source_id)
            .execute(&self.pool)
            .await
            .map_err(map_db)?;
        Ok(result.rows_affected() > 0)
    }

    async fn get_write_result(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
    ) -> DataResult<Option<SqlResult>> {
        let value: Option<Value> = sqlx::query_scalar(
            "SELECT result FROM mofa_sql_write_idempotency
             WHERE tenant_id = $1 AND idempotency_key = $2",
        )
        .bind(tenant_id)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        value
            .map(|v| {
                serde_json::from_value(v)
                    .map_err(|e| DataError::Storage(format!("corrupt write result: {e}")))
            })
            .transpose()
    }

    async fn record_write_result(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
        data_source_id: Uuid,
        result: &SqlResult,
    ) -> DataResult<bool> {
        let value = serde_json::to_value(result)
            .map_err(|e| DataError::Storage(format!("serialize write result: {e}")))?;
        let res = sqlx::query(
            "INSERT INTO mofa_sql_write_idempotency
                (tenant_id, idempotency_key, data_source_id, result, created_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (tenant_id, idempotency_key) DO NOTHING",
        )
        .bind(tenant_id)
        .bind(idempotency_key)
        .bind(data_source_id)
        .bind(value)
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(res.rows_affected() > 0)
    }
}

struct ServiceInner {
    pools: RwLock<HashMap<(Uuid, i64), PgPool>>,
    creation_lock: Mutex<()>,
    write_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

/// Tenant-aware PostgreSQL data source service.
///
/// Credentials are resolved lazily from [`SecretResolver`] references and
/// pooled connections are cached per data source revision.
#[derive(Clone)]
pub struct PostgresDataSourceService {
    store: Arc<dyn DataSourceStore>,
    resolver: Arc<dyn SecretResolver>,
    inner: Arc<ServiceInner>,
}

impl PostgresDataSourceService {
    /// Build a service over a data source store and secret resolver.
    pub fn new(store: Arc<dyn DataSourceStore>, resolver: Arc<dyn SecretResolver>) -> Self {
        Self {
            store,
            resolver,
            inner: Arc::new(ServiceInner {
                pools: RwLock::new(HashMap::new()),
                creation_lock: Mutex::new(()),
                write_locks: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// Build a service using the environment-backed resolver.
    pub fn with_env_resolver(store: Arc<dyn DataSourceStore>) -> Self {
        Self::new(store, Arc::new(crate::data::EnvSecretResolver))
    }

    /// Validate and write a new data source record. The `credential_ref`
    /// must reference a secret rather than contain a plaintext password.
    pub async fn create_data_source(
        &self,
        mut record: DataSourceRecord,
    ) -> DataResult<DataSourceRecord> {
        validate_record(&record)?;
        record.name = record.name.trim().to_string();
        self.store.create_data_source(&record).await?;
        Ok(record)
    }

    /// Validate and update a data source record, evicting cached pools.
    pub async fn update_data_source(
        &self,
        mut record: DataSourceRecord,
    ) -> DataResult<DataSourceRecord> {
        validate_record(&record)?;
        record.name = record.name.trim().to_string();
        record.updated_at = Utc::now();
        self.store.update_data_source(&record).await?;
        self.evict(&record.id).await;
        Ok(record)
    }

    /// Fetch a tenant-scoped data source.
    pub async fn get_data_source(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<DataSourceRecord> {
        self.store
            .get_data_source(tenant_id, data_source_id)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("data source {data_source_id}")))
    }

    /// List a tenant's data sources.
    pub async fn list_data_sources(&self, tenant_id: Uuid) -> DataResult<Vec<DataSourceRecord>> {
        self.store.list_data_sources(tenant_id).await
    }

    /// Delete a tenant-scoped data source and close its cached pool.
    pub async fn delete_data_source(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<bool> {
        let deleted = self
            .store
            .delete_data_source(tenant_id, data_source_id)
            .await?;
        if deleted {
            self.evict(&data_source_id).await;
        }
        Ok(deleted)
    }

    async fn evict(&self, data_source_id: &Uuid) {
        let mut pools = self.inner.pools.write().await;
        pools.retain(|(id, _), _| id != data_source_id);
    }

    async fn data_source_for(&self, tenant_id: Uuid, id: Uuid) -> DataResult<DataSourceRecord> {
        let record = self
            .store
            .get_data_source(tenant_id, id)
            .await?
            .ok_or_else(|| DataError::NotFound(format!("data source {id}")))?;
        if !record.enabled {
            return Err(DataError::Forbidden(format!(
                "data source {} is disabled",
                record.id
            )));
        }
        Ok(record)
    }

    async fn pool_for(&self, record: &DataSourceRecord) -> DataResult<PgPool> {
        let key = (record.id, record.updated_at.timestamp_micros());
        if let Some(pool) = self.inner.pools.read().await.get(&key).cloned() {
            return Ok(pool);
        }
        let _guard = self.inner.creation_lock.lock().await;
        if let Some(pool) = self.inner.pools.read().await.get(&key).cloned() {
            return Ok(pool);
        }
        if record.kind != DataSourceKind::Postgres {
            return Err(DataError::Unsupported(format!(
                "data source kind {} is not supported yet",
                record.kind.as_str()
            )));
        }
        let secret = self.resolver.resolve(&record.credential_ref).await?;
        let url = build_postgres_url(record, &secret);
        let result = PgPoolOptions::new()
            .max_connections(record.max_connections.clamp(1, 100))
            .acquire_timeout(Duration::from_millis(
                record.statement_timeout_ms.min(10_000),
            ))
            .connect(&url)
            .await;
        let pool = match result {
            Ok(pool) => pool,
            Err(err) => {
                let message = sanitize_error(&err.to_string(), &secret);
                return Err(DataError::QueryFailed(format!(
                    "failed to connect to data source {}: {message}",
                    record.id
                )));
            }
        };
        let mut pools = self.inner.pools.write().await;
        pools.retain(|(id, _), _| id != &record.id);
        pools.insert(key, pool.clone());
        Ok(pool)
    }

    async fn write_lock(&self, key: String) -> Arc<Mutex<()>> {
        let mut locks = self.inner.write_locks.lock().await;
        locks
            .entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

fn validate_record(record: &DataSourceRecord) -> DataResult<()> {
    if record.name.trim().is_empty() {
        return Err(DataError::InvalidInput(
            "data source name must not be empty".into(),
        ));
    }
    if record.host.trim().is_empty()
        || record.database.trim().is_empty()
        || record.username.trim().is_empty()
    {
        return Err(DataError::InvalidInput(
            "host, database and username must not be empty".into(),
        ));
    }
    if record.port == 0 {
        return Err(DataError::InvalidInput(
            "port must be greater than zero".into(),
        ));
    }
    if record.max_connections == 0 || record.max_connections > 1000 {
        return Err(DataError::InvalidInput(
            "max_connections must be between 1 and 1000".into(),
        ));
    }
    if record.statement_timeout_ms == 0 || record.max_rows == 0 {
        return Err(DataError::InvalidInput(
            "statement_timeout_ms and max_rows must be positive".into(),
        ));
    }
    let reference = record.credential_ref.trim();
    if reference.is_empty()
        || !reference.contains(':')
        || reference.starts_with("postgres://")
        || reference.starts_with("postgresql://")
        || reference
            .chars()
            .any(|c| c.is_whitespace() || c == '\n' || c == '\r')
    {
        return Err(DataError::InvalidInput(
            "credential_ref must be a secret reference such as env:VARIABLE_NAME; plaintext passwords or connection strings are not accepted".into(),
        ));
    }
    if let Some(mode) = &record.ssl_mode {
        const MODES: &[&str] = &[
            "disable",
            "allow",
            "prefer",
            "require",
            "verify-ca",
            "verify-full",
        ];
        if !MODES.contains(&mode.as_str()) {
            return Err(DataError::InvalidInput(
                "ssl_mode must be one of disable, allow, prefer, require, verify-ca, verify-full"
                    .into(),
            ));
        }
    }
    Ok(())
}

fn encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn build_postgres_url(record: &DataSourceRecord, secret: &str) -> String {
    let mut url = format!(
        "postgres://{}:{}@{}:{}/{}",
        encode_component(record.username.trim()),
        encode_component(secret),
        record.host.trim(),
        record.port,
        encode_component(record.database.trim())
    );
    if let Some(mode) = &record.ssl_mode {
        url.push_str("?sslmode=");
        url.push_str(mode);
    }
    url
}

fn sanitize_error(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        message.to_string()
    } else {
        message.replace(secret, "***")
    }
}

fn strip_leading_comments(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start();
        if let Some(rest) = sql.strip_prefix("--") {
            sql = rest.split_once('\n').map(|(_, r)| r).unwrap_or("");
            continue;
        }
        if let Some(rest) = sql.strip_prefix("/*") {
            sql = rest.split_once("*/").map(|(_, r)| r).unwrap_or("");
            continue;
        }
        return sql;
    }
}

fn first_keyword(sql: &str) -> String {
    strip_leading_comments(sql)
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("")
        .to_ascii_uppercase()
}

fn is_read_keyword(sql: &str) -> bool {
    matches!(
        first_keyword(sql).as_str(),
        "SELECT" | "WITH" | "SHOW" | "EXPLAIN" | "VALUES" | "TABLE"
    )
}

fn strip_trailing_semicolon(sql: &str) -> &str {
    sql.trim().trim_end_matches(';').trim()
}

/// Reject multiple SQL statements while allowing semicolons inside quotes.
fn ensure_single_statement(sql: &str) -> DataResult<()> {
    let trimmed = strip_trailing_semicolon(sql);
    if trimmed.is_empty() {
        return Err(DataError::InvalidInput(
            "SQL query must not be empty".into(),
        ));
    }
    let mut chars = trimmed.chars().peekable();
    let mut single = false;
    let mut double = false;
    let mut dollar_tag: Option<String> = None;
    while let Some(c) = chars.next() {
        if dollar_tag.is_some() {
            if c == '$' {
                let mut candidate = String::from("$");
                while let Some(&next) = chars.peek() {
                    if next == '$' {
                        candidate.push(chars.next().unwrap());
                        break;
                    }
                    if next.is_ascii_alphanumeric() || next == '_' {
                        candidate.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
                if dollar_tag.as_deref() == Some(candidate.as_str()) {
                    dollar_tag = None;
                }
            }
            continue;
        }
        if single {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    single = false;
                }
            }
            continue;
        }
        if double {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    double = false;
                }
            }
            continue;
        }
        match c {
            '\'' => single = true,
            '"' => double = true,
            '$' => {
                let mut tag = String::from("$");
                while let Some(&next) = chars.peek() {
                    if next == '$' {
                        tag.push(chars.next().unwrap());
                        dollar_tag = Some(tag);
                        break;
                    }
                    if next.is_ascii_alphanumeric() || next == '_' {
                        tag.push(chars.next().unwrap());
                    } else {
                        break;
                    }
                }
            }
            ';' => {
                return Err(DataError::InvalidInput(
                    "only a single SQL statement is allowed; use execute_batch for multiple statements"
                        .into(),
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn bind_json<'q>(
    query: Query<'q, Postgres, sqlx::postgres::PgArguments>,
    value: &'q Value,
) -> Query<'q, Postgres, sqlx::postgres::PgArguments> {
    match value {
        Value::Null => query.bind(Option::<String>::None),
        Value::Bool(v) => query.bind(*v),
        Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                query.bind(v)
            } else if let Some(v) = n.as_u64() {
                match i64::try_from(v) {
                    Ok(v) => query.bind(v),
                    Err(_) => query.bind(v.to_string()),
                }
            } else {
                query.bind(n.as_f64().unwrap_or(0.0))
            }
        }
        Value::String(v) => query.bind(v.as_str()),
        Value::Array(_) | Value::Object(_) => query.bind(Json(value.clone())),
    }
}

fn wrap_select(query: &str, param_count: usize) -> String {
    let base = strip_trailing_semicolon(query);
    format!(
        "SELECT row_to_json(_mofa_q)::text AS __mofa_row FROM (\n{base}\n) AS _mofa_q LIMIT ${}",
        param_count + 1
    )
}

fn row_to_map(row: &PgRow) -> Map<String, Value> {
    let mut map = Map::new();
    for (idx, column) in row.columns().iter().enumerate() {
        let type_name = column.type_info().name();
        let value = match type_name {
            "BOOL" => row
                .try_get::<bool, _>(idx)
                .map(Value::Bool)
                .unwrap_or(Value::Null),
            "INT2" => row
                .try_get::<i16, _>(idx)
                .map(|v| Value::from(v as i64))
                .unwrap_or(Value::Null),
            "INT4" => row
                .try_get::<i32, _>(idx)
                .map(|v| Value::from(v as i64))
                .unwrap_or(Value::Null),
            "INT8" => row
                .try_get::<i64, _>(idx)
                .map(Value::from)
                .unwrap_or(Value::Null),
            "FLOAT4" => row
                .try_get::<f32, _>(idx)
                .ok()
                .and_then(|v| serde_json::Number::from_f64(v as f64))
                .map(Value::Number)
                .unwrap_or(Value::Null),
            "FLOAT8" => row
                .try_get::<f64, _>(idx)
                .ok()
                .and_then(serde_json::Number::from_f64)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            "UUID" => row
                .try_get::<Uuid, _>(idx)
                .map(|v| Value::String(v.to_string()))
                .unwrap_or(Value::Null),
            "TIMESTAMPTZ" => row
                .try_get::<DateTime<Utc>, _>(idx)
                .map(|v| Value::String(v.to_rfc3339()))
                .unwrap_or(Value::Null),
            "TIMESTAMP" => row
                .try_get::<NaiveDateTime, _>(idx)
                .map(|v| Value::String(v.to_string()))
                .unwrap_or(Value::Null),
            "JSON" | "JSONB" => row.try_get::<Value, _>(idx).unwrap_or(Value::Null),
            "BYTEA" => row
                .try_get::<Vec<u8>, _>(idx)
                .map(|v| {
                    Value::String(base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        v,
                    ))
                })
                .unwrap_or(Value::Null),
            _ => row
                .try_get::<String, _>(idx)
                .map(Value::String)
                .unwrap_or(Value::Null),
        };
        map.insert(column.name().to_string(), value);
    }
    map
}

async fn execute_read_rows(
    pool: &PgPool,
    statement: &SqlStatement,
    max_rows: u32,
    read_only: bool,
) -> DataResult<SqlResult> {
    let query_text = statement.query.trim();
    let wrapped = wrap_select(query_text, statement.params.len());
    let limit = i64::from(max_rows.max(1));
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| DataError::QueryFailed(e.to_string()))?;
    if read_only {
        sqlx::query("SET TRANSACTION READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(|e| DataError::QueryFailed(e.to_string()))?;
    }
    let mut query = sqlx::query(&wrapped);
    for param in &statement.params {
        query = bind_json(query, param);
    }
    query = query.bind(limit);
    {
        let mut rows = Vec::new();
        let mut columns: Vec<String> = Vec::new();
        {
            let mut stream = query.fetch(&mut *tx);
            while let Some(row) = stream
                .try_next()
                .await
                .map_err(|e| DataError::QueryFailed(e.to_string()))?
            {
                let Some(text) = row
                    .try_get::<Option<String>, _>(0)
                    .map_err(|e| DataError::QueryFailed(e.to_string()))?
                else {
                    continue;
                };
                let parsed: Value = serde_json::from_str(&text)
                    .map_err(|e| DataError::QueryFailed(format!("invalid row JSON: {e}")))?;
                if let Value::Object(map) = parsed {
                    if columns.is_empty() {
                        columns = map.keys().cloned().collect();
                    }
                    rows.push(map);
                }
            }
        }
        tx.commit()
            .await
            .map_err(|e| DataError::QueryFailed(e.to_string()))?;
        let row_count = rows.len() as u64;
        Ok(SqlResult {
            columns,
            rows,
            row_count,
            affected_rows: None,
            replayed: false,
        })
    }
}

async fn execute_show_like(
    pool: &PgPool,
    statement: &SqlStatement,
    max_rows: u32,
) -> DataResult<SqlResult> {
    let mut query = sqlx::query(&statement.query);
    for param in &statement.params {
        query = bind_json(query, param);
    }
    let fetched = query
        .fetch_all(pool)
        .await
        .map_err(|e| DataError::QueryFailed(e.to_string()))?;
    let mut rows: Vec<Map<String, Value>> = fetched.iter().map(row_to_map).collect();
    rows.truncate(max_rows as usize);
    let columns = fetched
        .first()
        .map(|r| r.columns().iter().map(|c| c.name().to_string()).collect())
        .unwrap_or_default();
    Ok(SqlResult {
        columns,
        row_count: rows.len() as u64,
        rows,
        affected_rows: None,
        replayed: false,
    })
}

async fn bind_and_execute<'q>(
    query: Query<'q, Postgres, sqlx::postgres::PgArguments>,
    params: &'q [Value],
    executor: impl sqlx::Executor<'q, Database = Postgres>,
) -> DataResult<u64> {
    let mut q = query;
    for param in params {
        q = bind_json(q, param);
    }
    let outcome = q
        .execute(executor)
        .await
        .map_err(|e| DataError::QueryFailed(e.to_string()))?;
    Ok(outcome.rows_affected())
}

#[async_trait]
impl SqlExecutor for PostgresDataSourceService {
    async fn execute(&self, request: SqlRequest) -> DataResult<SqlResult> {
        ensure_single_statement(&request.statement.query)?;
        let record = self
            .data_source_for(request.tenant_id, request.data_source_id)
            .await?;
        if record.kind != DataSourceKind::Postgres {
            return Err(DataError::Unsupported(format!(
                "data source kind {} is not supported yet",
                record.kind.as_str()
            )));
        }
        if request.mode == SqlMode::Write && !record.allow_write {
            return Err(DataError::ReadOnly(format!(
                "data source {} does not allow writes",
                record.id
            )));
        }
        if request.mode == SqlMode::Read && !is_read_keyword(&request.statement.query) {
            return Err(DataError::ReadOnly(
                "write statements require SqlMode::Write and a write-enabled data source".into(),
            ));
        }
        if request.mode == SqlMode::Write && is_read_keyword(&request.statement.query) {
            return Err(DataError::InvalidInput(
                "read statement submitted with write mode".into(),
            ));
        }

        let timeout_ms = request
            .timeout_ms
            .unwrap_or(record.statement_timeout_ms)
            .max(1);
        let pool = self.pool_for(&record).await?;
        let max_rows = request
            .max_rows
            .unwrap_or(record.max_rows)
            .clamp(1, record.max_rows.max(1));

        if request.mode == SqlMode::Read {
            let statement = request.statement;
            let fut = async {
                if first_keyword(&statement.query) == "SHOW" {
                    execute_show_like(&pool, &statement, max_rows).await
                } else {
                    execute_read_rows(&pool, &statement, max_rows, true).await
                }
            };
            return match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
                Ok(result) => result,
                Err(_) => Err(DataError::Timeout(format!("query exceeded {timeout_ms}ms"))),
            };
        }

        let key = request
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty());
        let lock = if let Some(key) = key {
            if let Some(mut prior) = self.store.get_write_result(request.tenant_id, key).await? {
                prior.replayed = true;
                return Ok(prior);
            }
            Some(
                self.write_lock(format!("{}:{key}", request.tenant_id))
                    .await,
            )
        } else {
            None
        };
        let _guard = match &lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Some(key) = key
            && let Some(mut prior) = self.store.get_write_result(request.tenant_id, key).await?
        {
            prior.replayed = true;
            return Ok(prior);
        }

        let statement = request.statement;
        let result = match tokio::time::timeout(
            Duration::from_millis(timeout_ms),
            bind_and_execute(sqlx::query(&statement.query), &statement.params, &pool),
        )
        .await
        {
            Ok(Ok(affected)) => SqlResult {
                columns: Vec::new(),
                rows: Vec::new(),
                row_count: 0,
                affected_rows: Some(affected),
                replayed: false,
            },
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                return Err(DataError::Timeout(format!(
                    "statement exceeded {timeout_ms}ms"
                )));
            }
        };
        if let Some(key) = key {
            let inserted = self
                .store
                .record_write_result(request.tenant_id, key, request.data_source_id, &result)
                .await?;
            if !inserted
                && let Some(mut prior) = self.store.get_write_result(request.tenant_id, key).await?
            {
                prior.replayed = true;
                return Ok(prior);
            }
        }
        Ok(result)
    }

    async fn execute_batch(&self, request: SqlBatchRequest) -> DataResult<Vec<SqlResult>> {
        if request.statements.is_empty() {
            return Err(DataError::InvalidInput(
                "batch must contain at least one statement".into(),
            ));
        }
        for statement in &request.statements {
            ensure_single_statement(&statement.query)?;
        }
        let record = self
            .data_source_for(request.tenant_id, request.data_source_id)
            .await?;
        if request.mode == SqlMode::Write && !record.allow_write {
            return Err(DataError::ReadOnly(format!(
                "data source {} does not allow writes",
                record.id
            )));
        }
        if request.mode == SqlMode::Read {
            let mut out = Vec::with_capacity(request.statements.len());
            for statement in request.statements {
                out.push(
                    self.execute(SqlRequest {
                        tenant_id: request.tenant_id,
                        data_source_id: request.data_source_id,
                        statement,
                        mode: SqlMode::Read,
                        max_rows: None,
                        timeout_ms: request.timeout_ms,
                        idempotency_key: None,
                    })
                    .await?,
                );
            }
            return Ok(out);
        }
        if !record.allow_write {
            return Err(DataError::ReadOnly(
                "batch write requires allow_write".into(),
            ));
        }
        let pool = self.pool_for(&record).await?;
        let timeout_ms = request
            .timeout_ms
            .unwrap_or(record.statement_timeout_ms)
            .max(1);
        let fut = async {
            if request.transactional {
                let mut tx = pool
                    .begin()
                    .await
                    .map_err(|e| DataError::QueryFailed(e.to_string()))?;
                let mut results = Vec::with_capacity(request.statements.len());
                for statement in &request.statements {
                    let affected = bind_and_execute(
                        sqlx::query(&statement.query),
                        &statement.params,
                        &mut *tx,
                    )
                    .await?;
                    results.push(SqlResult {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        row_count: 0,
                        affected_rows: Some(affected),
                        replayed: false,
                    });
                }
                tx.commit()
                    .await
                    .map_err(|e| DataError::QueryFailed(e.to_string()))?;
                Ok::<_, DataError>(results)
            } else {
                let mut results = Vec::with_capacity(request.statements.len());
                for statement in &request.statements {
                    let affected =
                        bind_and_execute(sqlx::query(&statement.query), &statement.params, &pool)
                            .await?;
                    results.push(SqlResult {
                        columns: Vec::new(),
                        rows: Vec::new(),
                        row_count: 0,
                        affected_rows: Some(affected),
                        replayed: false,
                    });
                }
                Ok(results)
            }
        };
        match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
            Ok(result) => result,
            Err(_) => Err(DataError::Timeout(format!("batch exceeded {timeout_ms}ms"))),
        }
    }

    async fn introspect_schema(
        &self,
        tenant_id: Uuid,
        data_source_id: Uuid,
    ) -> DataResult<Vec<TableInfo>> {
        let record = self.data_source_for(tenant_id, data_source_id).await?;
        let pool = self.pool_for(&record).await?;
        let rows = sqlx::query(
            "SELECT table_schema, table_name, column_name, data_type, is_nullable
             FROM information_schema.columns
             WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
             ORDER BY table_schema, table_name, ordinal_position",
        )
        .fetch_all(&pool)
        .await
        .map_err(|e| DataError::QueryFailed(e.to_string()))?;
        let mut tables: Vec<TableInfo> = Vec::new();
        for row in rows {
            let schema: String = row.try_get("table_schema").map_err(map_db)?;
            let name: String = row.try_get("table_name").map_err(map_db)?;
            let column = ColumnInfo {
                name: row.try_get("column_name").map_err(map_db)?,
                data_type: row.try_get("data_type").map_err(map_db)?,
                nullable: row.try_get::<String, _>("is_nullable").map_err(map_db)? == "YES",
            };
            if let Some(last) = tables.last_mut()
                && last.schema == schema
                && last.name == name
            {
                last.columns.push(column);
            } else {
                tables.push(TableInfo {
                    schema,
                    name,
                    columns: vec![column],
                });
            }
        }
        Ok(tables)
    }
}
