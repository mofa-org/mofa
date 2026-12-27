-- Tenant data sources (credential references only) and SQL write idempotency.
CREATE TABLE IF NOT EXISTS mofa_data_sources (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    database_name TEXT NOT NULL,
    username TEXT NOT NULL,
    credential_ref TEXT NOT NULL,
    ssl_mode TEXT,
    max_connections INTEGER NOT NULL,
    statement_timeout_ms BIGINT NOT NULL,
    max_rows INTEGER NOT NULL,
    allow_write BOOLEAN NOT NULL DEFAULT FALSE,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, name)
);

CREATE INDEX IF NOT EXISTS idx_mofa_data_sources_tenant
    ON mofa_data_sources (tenant_id, created_at DESC);

CREATE TABLE IF NOT EXISTS mofa_sql_write_idempotency (
    tenant_id UUID NOT NULL,
    idempotency_key TEXT NOT NULL,
    data_source_id UUID NOT NULL,
    result JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, idempotency_key)
);
