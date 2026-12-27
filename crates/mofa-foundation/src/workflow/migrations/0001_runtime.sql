-- Durable workflow definitions, runs, node runs, checkpoints and events.
CREATE TABLE IF NOT EXISTS mofa_workflow_definitions (
    tenant_id UUID NOT NULL,
    workflow_id TEXT NOT NULL,
    version TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    definition JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (tenant_id, workflow_id, version)
);

CREATE INDEX IF NOT EXISTS idx_mofa_workflow_definitions_latest
    ON mofa_workflow_definitions (tenant_id, workflow_id, updated_at DESC);

CREATE TABLE IF NOT EXISTS mofa_workflow_runs (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL,
    workflow_id TEXT NOT NULL,
    workflow_version TEXT NOT NULL,
    status TEXT NOT NULL,
    input JSONB NOT NULL,
    output JSONB,
    current_node_id TEXT,
    error TEXT,
    idempotency_key TEXT,
    created_by UUID,
    created_at TIMESTAMPTZ NOT NULL,
    started_at TIMESTAMPTZ,
    completed_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_mofa_workflow_runs_idempotency
    ON mofa_workflow_runs (tenant_id, idempotency_key)
    WHERE idempotency_key IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_mofa_workflow_runs_tenant_status
    ON mofa_workflow_runs (tenant_id, status, created_at DESC);

CREATE TABLE IF NOT EXISTS mofa_workflow_node_runs (
    id UUID PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES mofa_workflow_runs(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    node_type TEXT NOT NULL,
    status TEXT NOT NULL,
    attempt INTEGER NOT NULL DEFAULT 0,
    input JSONB NOT NULL,
    output JSONB,
    error TEXT,
    started_at TIMESTAMPTZ NOT NULL,
    completed_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (run_id, node_id)
);

CREATE INDEX IF NOT EXISTS idx_mofa_workflow_node_runs_run
    ON mofa_workflow_node_runs (run_id, started_at, id);

CREATE TABLE IF NOT EXISTS mofa_workflow_checkpoints (
    run_id UUID PRIMARY KEY REFERENCES mofa_workflow_runs(id) ON DELETE CASCADE,
    state JSONB NOT NULL,
    next_node_id TEXT,
    waiting_node_id TEXT,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS mofa_workflow_events (
    id UUID PRIMARY KEY,
    run_id UUID NOT NULL REFERENCES mofa_workflow_runs(id) ON DELETE CASCADE,
    seq BIGINT GENERATED ALWAYS AS IDENTITY,
    event_type TEXT NOT NULL,
    node_id TEXT,
    payload JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_mofa_workflow_events_run_seq
    ON mofa_workflow_events (run_id, seq);
