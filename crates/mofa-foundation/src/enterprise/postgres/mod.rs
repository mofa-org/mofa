//! PostgreSQL implementation of the enterprise [`EnterpriseStore`] contract.
//!
//! All tables are prefixed with `mofa_` and created through versioned,
//! idempotent migrations. The store is the only place where enterprise
//! persistence concerns (SQL, transactions, row locking) live.

mod billing;
mod credits;
mod identity;
mod payments;
mod pricing;
mod usage;

use chrono::Utc;
use mofa_kernel::enterprise::{EnterpriseError, EnterpriseResult};
use sqlx::postgres::{PgPool, PgPoolOptions};
use sqlx::{Postgres, Transaction};
use std::time::Duration;

/// Migration versions and their SQL definitions, compiled into the binary.
const MIGRATIONS: &[(&str, &str)] = &[
    (
        "0001_identity",
        include_str!("../migrations/postgres/0001_identity.sql"),
    ),
    (
        "0002_pricing_credits",
        include_str!("../migrations/postgres/0002_pricing_credits.sql"),
    ),
    (
        "0003_usage_budgets",
        include_str!("../migrations/postgres/0003_usage_budgets.sql"),
    ),
    (
        "0004_billing",
        include_str!("../migrations/postgres/0004_billing.sql"),
    ),
    (
        "0005_payments",
        include_str!("../migrations/postgres/0005_payments.sql"),
    ),
];

/// PostgreSQL-backed enterprise store.
#[derive(Debug, Clone)]
pub struct PostgresEnterpriseStore {
    pub(super) pool: PgPool,
}

impl PostgresEnterpriseStore {
    /// Connect to PostgreSQL using the given connection URL.
    pub async fn connect(url: &str) -> EnterpriseResult<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(20)
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Connect to PostgreSQL and scope every connection to `schema`.
    ///
    /// The schema is created if it does not exist. This is primarily useful
    /// for integration tests that need isolated table namespaces.
    pub async fn connect_with_schema(url: &str, schema: &str) -> EnterpriseResult<Self> {
        if !schema
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(EnterpriseError::InvalidInput(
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
            .parse::<sqlx::postgres::PgConnectOptions>()
            .map_err(|e| EnterpriseError::InvalidInput(format!("invalid database URL: {e}")))?
            .options([("search_path", schema)]);
        let pool = PgPoolOptions::new()
            .max_connections(20)
            .acquire_timeout(Duration::from_secs(10))
            .connect_with(options)
            .await
            .map_err(map_db)?;
        Ok(Self { pool })
    }

    /// Connect using the `DATABASE_URL` environment variable.
    pub async fn from_env() -> EnterpriseResult<Self> {
        let url = std::env::var("DATABASE_URL").map_err(|_| {
            EnterpriseError::InvalidInput("DATABASE_URL environment variable not set".to_string())
        })?;
        Self::connect(&url).await
    }

    /// Borrow the underlying connection pool.
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Apply all pending enterprise migrations in order.
    ///
    /// Safe to call repeatedly and from concurrent processes: each migration
    /// runs in its own transaction and is recorded in
    /// `mofa_enterprise_schema_migrations`.
    pub async fn run_migrations(&self) -> EnterpriseResult<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS mofa_enterprise_schema_migrations (
                version TEXT PRIMARY KEY,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )",
        )
        .execute(&self.pool)
        .await
        .map_err(map_db)?;

        for (version, sql) in MIGRATIONS {
            let mut tx = self.pool.begin().await.map_err(map_db)?;
            // Serialize concurrent migrators.
            sqlx::query("SELECT pg_advisory_xact_lock(733199001)")
                .execute(&mut *tx)
                .await
                .map_err(map_db)?;
            let already: Option<String> = sqlx::query_scalar(
                "SELECT version FROM mofa_enterprise_schema_migrations WHERE version = $1",
            )
            .bind(version)
            .fetch_optional(&mut *tx)
            .await
            .map_err(map_db)?;
            if already.is_none() {
                sqlx::raw_sql(sql).execute(&mut *tx).await.map_err(map_db)?;
                sqlx::query(
                    "INSERT INTO mofa_enterprise_schema_migrations (version, applied_at) VALUES ($1, $2)",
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
    pub async fn applied_migrations(&self) -> EnterpriseResult<Vec<String>> {
        sqlx::query_scalar("SELECT version FROM mofa_enterprise_schema_migrations ORDER BY version")
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)
    }

    /// Check whether the database is reachable.
    pub async fn health_check(&self) -> EnterpriseResult<()> {
        sqlx::query_scalar::<_, i32>("SELECT 1")
            .fetch_one(&self.pool)
            .await
            .map_err(map_db)?;
        Ok(())
    }
}

/// Map a `sqlx` error to the unified enterprise error type.
pub(crate) fn map_db(err: sqlx::Error) -> EnterpriseError {
    if let sqlx::Error::Database(db) = &err {
        match db.code().as_deref() {
            Some("23505") => {
                return EnterpriseError::AlreadyExists(db.message().to_string());
            }
            Some("23503") | Some("23514") | Some("23502") => {
                return EnterpriseError::InvalidInput(db.message().to_string());
            }
            _ => {}
        }
    }
    EnterpriseError::Storage(err.to_string())
}

/// Acquire a transaction-scoped advisory lock keyed by a string.
pub(crate) async fn advisory_lock(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
) -> EnterpriseResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(key)
        .execute(&mut **tx)
        .await
        .map_err(map_db)?;
    Ok(())
}

pub(crate) fn parse_currency_str(
    value: &str,
) -> EnterpriseResult<mofa_kernel::enterprise::Currency> {
    mofa_kernel::enterprise::Currency::from_code(value).ok_or_else(|| {
        EnterpriseError::Storage(format!("unknown currency value in database: {value}"))
    })
}
