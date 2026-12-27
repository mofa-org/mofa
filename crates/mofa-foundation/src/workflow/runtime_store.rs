//! PostgreSQL implementation of the durable workflow runtime store.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mofa_kernel::workflow::{
    NodeRunStatus, WorkflowCheckpoint, WorkflowDefinitionRecord, WorkflowEvent, WorkflowNodeRun,
    WorkflowRun, WorkflowRunStatus, WorkflowRuntimeError, WorkflowRuntimeResult,
    WorkflowRuntimeStore,
};
use serde_json::Value;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Postgres, Row, Transaction};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const MIGRATIONS: &[(&str, &str)] = &[
    ("0001_runtime", include_str!("migrations/0001_runtime.sql")),
    (
        "0002_versions",
        include_str!("migrations/0002_versions.sql"),
    ),
];
const MIGRATION_LOCK_KEY: i64 = 733199011;

/// PostgreSQL-backed durable workflow store.
#[derive(Debug, Clone)]
pub struct PostgresWorkflowRuntimeStore {
    pool: PgPool,
}

impl PostgresWorkflowRuntimeStore {
    /// Connect using a PostgreSQL URL.
    pub async fn connect(url: &str) -> WorkflowRuntimeResult<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(20)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Connect scoped to an isolated schema, creating it when needed.
    pub async fn connect_with_schema(url: &str, schema: &str) -> WorkflowRuntimeResult<Self> {
        if !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(WorkflowRuntimeError::InvalidInput(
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
            .map_err(|e| WorkflowRuntimeError::InvalidInput(format!("invalid database URL: {e}")))?
            .options([("search_path", schema)]);
        let pool = PgPoolOptions::new()
            .max_connections(20)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Wrap an existing pool.
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// Borrow the underlying pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Apply the workflow runtime migration idempotently.
    pub async fn run_migrations(&self) -> WorkflowRuntimeResult<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS mofa_workflow_schema_migrations (
                version TEXT PRIMARY KEY,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(map_db)?;

        for (version, sql) in MIGRATIONS {
            let mut tx = self.pool.begin().await.map_err(map_db)?;
            sqlx::query("SELECT pg_advisory_xact_lock($1)")
                .bind(MIGRATION_LOCK_KEY)
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
            let exists: Option<String> = sqlx::query_scalar(
                "SELECT version FROM mofa_workflow_schema_migrations WHERE version = $1",
            )
            .bind(version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?;
            if exists.is_none() {
                sqlx::raw_sql(sql).execute(&mut *tx).await.map_err(map_db)?;
                sqlx::query(
                    "INSERT INTO mofa_workflow_schema_migrations (version, applied_at) VALUES ($1, $2)",
                )
                .bind(version)
                .bind(Utc::now())
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
            }
            tx.commit().await.map_err(map_db)?;
        }
        Ok(())
    }

    /// List migration versions that have been applied.
    pub async fn applied_migrations(&self) -> WorkflowRuntimeResult<Vec<String>> {
        sqlx::query_scalar("SELECT version FROM mofa_workflow_schema_migrations ORDER BY version")
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)
    }
}

fn map_db(err: sqlx::Error) -> WorkflowRuntimeError {
    if let sqlx::Error::Database(db) = &err {
        match db.code().as_deref() {
            Some("23505") => {
                return WorkflowRuntimeError::Conflict(db.message().to_string());
            }
            Some("23503") | Some("23514") | Some("23502") | Some("22P02") => {
                return WorkflowRuntimeError::InvalidInput(db.message().to_string());
            }
            _ => {}
        }
    }
    WorkflowRuntimeError::Storage(err.to_string())
}

fn row_to_definition(
    row: &sqlx::postgres::PgRow,
) -> WorkflowRuntimeResult<WorkflowDefinitionRecord> {
    Ok(WorkflowDefinitionRecord {
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        workflow_id: row.try_get("workflow_id").map_err(map_db)?,
        version: row.try_get("version").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        description: row.try_get("description").map_err(map_db)?,
        definition: row.try_get::<Value, _>("definition").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn row_to_run(row: &sqlx::postgres::PgRow) -> WorkflowRuntimeResult<WorkflowRun> {
    let status: String = row.try_get("status").map_err(map_db)?;
    Ok(WorkflowRun {
        id: row.try_get("id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        workflow_id: row.try_get("workflow_id").map_err(map_db)?,
        workflow_version: row.try_get("workflow_version").map_err(map_db)?,
        status: WorkflowRunStatus::parse(&status)?,
        input: row.try_get("input").map_err(map_db)?,
        output: row.try_get("output").map_err(map_db)?,
        current_node_id: row.try_get("current_node_id").map_err(map_db)?,
        error: row.try_get("error").map_err(map_db)?,
        idempotency_key: row.try_get("idempotency_key").map_err(map_db)?,
        created_by: row.try_get("created_by").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        started_at: row.try_get("started_at").map_err(map_db)?,
        completed_at: row.try_get("completed_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn row_to_node_run(row: &sqlx::postgres::PgRow) -> WorkflowRuntimeResult<WorkflowNodeRun> {
    let status: String = row.try_get("status").map_err(map_db)?;
    Ok(WorkflowNodeRun {
        id: row.try_get("id").map_err(map_db)?,
        run_id: row.try_get("run_id").map_err(map_db)?,
        node_id: row.try_get("node_id").map_err(map_db)?,
        node_type: row.try_get("node_type").map_err(map_db)?,
        status: NodeRunStatus::parse(&status)?,
        attempt: row.try_get::<i32, _>("attempt").map_err(map_db)? as u32,
        input: row.try_get("input").map_err(map_db)?,
        output: row.try_get("output").map_err(map_db)?,
        error: row.try_get("error").map_err(map_db)?,
        started_at: row.try_get("started_at").map_err(map_db)?,
        completed_at: row.try_get("completed_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn row_to_event(row: &sqlx::postgres::PgRow) -> WorkflowRuntimeResult<WorkflowEvent> {
    Ok(WorkflowEvent {
        id: row.try_get("id").map_err(map_db)?,
        run_id: row.try_get("run_id").map_err(map_db)?,
        seq: row.try_get("seq").map_err(map_db)?,
        event_type: row.try_get("event_type").map_err(map_db)?,
        node_id: row.try_get("node_id").map_err(map_db)?,
        payload: row.try_get("payload").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
    })
}

const RUN_COLUMNS: &str = "id, tenant_id, workflow_id, workflow_version, status, input, output, \
    current_node_id, error, idempotency_key, created_by, created_at, started_at, completed_at, updated_at";
const NODE_COLUMNS: &str = "id, run_id, node_id, node_type, status, attempt, input, output, error, \
    started_at, completed_at, updated_at";
const EVENT_COLUMNS: &str = "id, run_id, seq, event_type, node_id, payload, created_at";

#[async_trait]
impl WorkflowRuntimeStore for PostgresWorkflowRuntimeStore {
    async fn save_definition(
        &self,
        definition: &WorkflowDefinitionRecord,
    ) -> WorkflowRuntimeResult<()> {
        sqlx::query(
            "INSERT INTO mofa_workflow_definitions
                (tenant_id, workflow_id, version, name, description, definition, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (tenant_id, workflow_id, version) DO UPDATE SET
                name = EXCLUDED.name,
                description = EXCLUDED.description,
                definition = EXCLUDED.definition,
                updated_at = EXCLUDED.updated_at",
        )
        .bind(definition.tenant_id)
        .bind(&definition.workflow_id)
        .bind(&definition.version)
        .bind(&definition.name)
        .bind(&definition.description)
        .bind(&definition.definition)
        .bind(definition.created_at)
        .bind(definition.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
        version: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>> {
        let row = sqlx::query(
            "SELECT tenant_id, workflow_id, version, name, description, definition, created_at, updated_at
             FROM mofa_workflow_definitions
             WHERE tenant_id = $1 AND workflow_id = $2 AND version = $3",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_definition).transpose()
    }

    async fn latest_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>> {
        let row = sqlx::query(
            "SELECT tenant_id, workflow_id, version, name, description, definition, created_at, updated_at
             FROM mofa_workflow_definitions
             WHERE tenant_id = $1 AND workflow_id = $2
             ORDER BY updated_at DESC, created_at DESC, version DESC
             LIMIT 1",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_definition).transpose()
    }

    async fn list_definitions(
        &self,
        tenant_id: Uuid,
    ) -> WorkflowRuntimeResult<Vec<WorkflowDefinitionRecord>> {
        let rows = sqlx::query(
            "SELECT tenant_id, workflow_id, version, name, description, definition, created_at, updated_at
             FROM mofa_workflow_definitions
             WHERE tenant_id = $1
             ORDER BY updated_at DESC, workflow_id ASC, version DESC",
        )
        .bind(tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_definition).collect()
    }

    async fn list_definition_versions(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Vec<WorkflowDefinitionRecord>> {
        let rows = sqlx::query(
            "SELECT tenant_id, workflow_id, version, name, description, definition, created_at, updated_at
             FROM mofa_workflow_definitions
             WHERE tenant_id = $1 AND workflow_id = $2
             ORDER BY created_at DESC, updated_at DESC, version DESC",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_definition).collect()
    }

    async fn get_active_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowDefinitionRecord>> {
        let row = sqlx::query(
            "SELECT d.tenant_id, d.workflow_id, d.version, d.name, d.description,
                    d.definition, d.created_at, d.updated_at
             FROM mofa_workflow_active_versions a
             JOIN mofa_workflow_definitions d
               ON d.tenant_id = a.tenant_id
              AND d.workflow_id = a.workflow_id
              AND d.version = a.version
             WHERE a.tenant_id = $1 AND a.workflow_id = $2",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        match row {
            Some(row) => Ok(Some(row_to_definition(&row)?)),
            None => self.latest_definition(tenant_id, workflow_id).await,
        }
    }

    async fn set_active_definition(
        &self,
        tenant_id: Uuid,
        workflow_id: &str,
        version: &str,
    ) -> WorkflowRuntimeResult<()> {
        let exists: Option<String> = sqlx::query_scalar(
            "SELECT version FROM mofa_workflow_definitions
             WHERE tenant_id = $1 AND workflow_id = $2 AND version = $3",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        if exists.is_none() {
            return Err(WorkflowRuntimeError::NotFound(format!(
                "workflow {workflow_id} version {version}"
            )));
        }
        sqlx::query(
            "INSERT INTO mofa_workflow_active_versions
                (tenant_id, workflow_id, version, activated_at)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (tenant_id, workflow_id) DO UPDATE SET
                version = EXCLUDED.version,
                activated_at = EXCLUDED.activated_at",
        )
        .bind(tenant_id)
        .bind(workflow_id)
        .bind(version)
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn create_run(&self, run: &WorkflowRun) -> WorkflowRuntimeResult<WorkflowRun> {
        sqlx::query(
            "INSERT INTO mofa_workflow_runs
                (id, tenant_id, workflow_id, workflow_version, status, input, output,
                 current_node_id, error, idempotency_key, created_by, created_at,
                 started_at, completed_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)",
        )
        .bind(run.id)
        .bind(run.tenant_id)
        .bind(&run.workflow_id)
        .bind(&run.workflow_version)
        .bind(run.status.as_str())
        .bind(&run.input)
        .bind(&run.output)
        .bind(&run.current_node_id)
        .bind(&run.error)
        .bind(&run.idempotency_key)
        .bind(run.created_by)
        .bind(run.created_at)
        .bind(run.started_at)
        .bind(run.completed_at)
        .bind(run.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(run.clone())
    }

    async fn find_run_by_idempotency(
        &self,
        tenant_id: Uuid,
        idempotency_key: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowRun>> {
        let row = sqlx::query(&format!(
            "SELECT {RUN_COLUMNS} FROM mofa_workflow_runs
             WHERE tenant_id = $1 AND idempotency_key = $2"
        ))
        .bind(tenant_id)
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_run).transpose()
    }

    async fn update_run(&self, run: &WorkflowRun) -> WorkflowRuntimeResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_workflow_runs SET
                status = $2, output = $3, current_node_id = $4, error = $5,
                started_at = $6, completed_at = $7, updated_at = $8
             WHERE id = $1",
        )
        .bind(run.id)
        .bind(run.status.as_str())
        .bind(&run.output)
        .bind(&run.current_node_id)
        .bind(&run.error)
        .bind(run.started_at)
        .bind(run.completed_at)
        .bind(run.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(WorkflowRuntimeError::NotFound(format!(
                "workflow run {}",
                run.id
            )));
        }
        Ok(())
    }

    async fn get_run(
        &self,
        tenant_id: Uuid,
        run_id: Uuid,
    ) -> WorkflowRuntimeResult<Option<WorkflowRun>> {
        let row = sqlx::query(&format!(
            "SELECT {RUN_COLUMNS} FROM mofa_workflow_runs WHERE tenant_id = $1 AND id = $2"
        ))
        .bind(tenant_id)
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_run).transpose()
    }

    async fn get_run_unscoped(&self, run_id: Uuid) -> WorkflowRuntimeResult<Option<WorkflowRun>> {
        let row = sqlx::query(&format!(
            "SELECT {RUN_COLUMNS} FROM mofa_workflow_runs WHERE id = $1"
        ))
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_run).transpose()
    }

    async fn list_runs(
        &self,
        tenant_id: Uuid,
        workflow_id: Option<&str>,
        status: Option<WorkflowRunStatus>,
        limit: i64,
    ) -> WorkflowRuntimeResult<Vec<WorkflowRun>> {
        let rows = sqlx::query(&format!(
            "SELECT {RUN_COLUMNS} FROM mofa_workflow_runs
             WHERE tenant_id = $1
               AND ($2::text IS NULL OR workflow_id = $2)
               AND ($3::text IS NULL OR status = $3)
             ORDER BY created_at DESC, id DESC
             LIMIT $4"
        ))
        .bind(tenant_id)
        .bind(workflow_id)
        .bind(status.map(|s| s.as_str()))
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_run).collect()
    }

    async fn list_recoverable_runs(&self, limit: i64) -> WorkflowRuntimeResult<Vec<WorkflowRun>> {
        let rows = sqlx::query(&format!(
            "SELECT {RUN_COLUMNS} FROM mofa_workflow_runs
             WHERE status IN ('pending', 'running')
             ORDER BY created_at ASC
             LIMIT $1"
        ))
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_run).collect()
    }

    async fn upsert_node_run(&self, node: &WorkflowNodeRun) -> WorkflowRuntimeResult<()> {
        sqlx::query(
            "INSERT INTO mofa_workflow_node_runs
                (id, run_id, node_id, node_type, status, attempt, input, output, error,
                 started_at, completed_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (run_id, node_id) DO UPDATE SET
                status = EXCLUDED.status,
                attempt = EXCLUDED.attempt,
                input = EXCLUDED.input,
                output = EXCLUDED.output,
                error = EXCLUDED.error,
                completed_at = EXCLUDED.completed_at,
                updated_at = EXCLUDED.updated_at",
        )
        .bind(node.id)
        .bind(node.run_id)
        .bind(&node.node_id)
        .bind(&node.node_type)
        .bind(node.status.as_str())
        .bind(node.attempt as i32)
        .bind(&node.input)
        .bind(&node.output)
        .bind(&node.error)
        .bind(node.started_at)
        .bind(node.completed_at)
        .bind(node.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_node_run(
        &self,
        run_id: Uuid,
        node_id: &str,
    ) -> WorkflowRuntimeResult<Option<WorkflowNodeRun>> {
        let row = sqlx::query(&format!(
            "SELECT {NODE_COLUMNS} FROM mofa_workflow_node_runs
             WHERE run_id = $1 AND node_id = $2"
        ))
        .bind(run_id)
        .bind(node_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        row.as_ref().map(row_to_node_run).transpose()
    }

    async fn list_node_runs(&self, run_id: Uuid) -> WorkflowRuntimeResult<Vec<WorkflowNodeRun>> {
        let rows = sqlx::query(&format!(
            "SELECT {NODE_COLUMNS} FROM mofa_workflow_node_runs
             WHERE run_id = $1 ORDER BY started_at ASC, id ASC"
        ))
        .bind(run_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_node_run).collect()
    }

    async fn save_checkpoint(&self, checkpoint: &WorkflowCheckpoint) -> WorkflowRuntimeResult<()> {
        sqlx::query(
            "INSERT INTO mofa_workflow_checkpoints
                (run_id, state, next_node_id, waiting_node_id, updated_at)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (run_id) DO UPDATE SET
                state = EXCLUDED.state,
                next_node_id = EXCLUDED.next_node_id,
                waiting_node_id = EXCLUDED.waiting_node_id,
                updated_at = EXCLUDED.updated_at",
        )
        .bind(checkpoint.run_id)
        .bind(&checkpoint.state)
        .bind(&checkpoint.next_node_id)
        .bind(&checkpoint.waiting_node_id)
        .bind(checkpoint.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_checkpoint(
        &self,
        run_id: Uuid,
    ) -> WorkflowRuntimeResult<Option<WorkflowCheckpoint>> {
        let row = sqlx::query(
            "SELECT run_id, state, next_node_id, waiting_node_id, updated_at
             FROM mofa_workflow_checkpoints WHERE run_id = $1",
        )
        .bind(run_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(map_db)?;
        let Some(row) = row else {
            return Ok(None);
        };
        Ok(Some(WorkflowCheckpoint {
            run_id: row.try_get("run_id").map_err(map_db)?,
            state: row.try_get("state").map_err(map_db)?,
            next_node_id: row.try_get("next_node_id").map_err(map_db)?,
            waiting_node_id: row.try_get("waiting_node_id").map_err(map_db)?,
            updated_at: row.try_get("updated_at").map_err(map_db)?,
        }))
    }

    async fn append_event(&self, event: &WorkflowEvent) -> WorkflowRuntimeResult<WorkflowEvent> {
        let id = Uuid::now_v7();
        let row = sqlx::query(
            "INSERT INTO mofa_workflow_events
                (id, run_id, event_type, node_id, payload, created_at)
             VALUES ($1, $2, $3, $4, $5, $6)
             RETURNING id, run_id, seq, event_type, node_id, payload, created_at",
        )
        .bind(id)
        .bind(event.run_id)
        .bind(&event.event_type)
        .bind(&event.node_id)
        .bind(&event.payload)
        .bind(Utc::now())
        .fetch_one(&self.pool)
        .await
        .map_err(map_db)?;
        row_to_event(&row)
    }

    async fn list_events(
        &self,
        run_id: Uuid,
        after_seq: i64,
        limit: i64,
    ) -> WorkflowRuntimeResult<Vec<WorkflowEvent>> {
        let rows = sqlx::query(&format!(
            "SELECT {EVENT_COLUMNS} FROM mofa_workflow_events
             WHERE run_id = $1 AND seq > $2
             ORDER BY seq ASC LIMIT $3"
        ))
        .bind(run_id)
        .bind(after_seq)
        .bind(limit.clamp(1, 1000))
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(row_to_event).collect()
    }
}

/// Helper for transaction-scoped row updates used by tests/tools.
#[allow(dead_code)]
async fn _tx_touch(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> WorkflowRuntimeResult<()> {
    sqlx::query("UPDATE mofa_workflow_runs SET updated_at = $2 WHERE id = $1")
        .bind(id)
        .bind::<DateTime<Utc>>(Utc::now())
        .execute(&mut **tx)
        .await
        .map_err(map_db)?;
    Ok(())
}

/// Arc helper for callers holding trait objects.
pub fn shared_workflow_store(store: PostgresWorkflowRuntimeStore) -> Arc<dyn WorkflowRuntimeStore> {
    Arc::new(store)
}
