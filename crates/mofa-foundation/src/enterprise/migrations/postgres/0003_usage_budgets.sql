-- Usage ledger and persistent budgets.

CREATE TABLE IF NOT EXISTS mofa_usage_record (
    id UUID PRIMARY KEY,
    request_id TEXT NOT NULL UNIQUE,
    tenant_id UUID NOT NULL,
    user_id UUID NULL,
    agent_id TEXT NULL,
    session_id TEXT NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    prompt_tokens INTEGER NOT NULL CHECK (prompt_tokens >= 0),
    completion_tokens INTEGER NOT NULL CHECK (completion_tokens >= 0),
    cached_tokens INTEGER NOT NULL DEFAULT 0 CHECK (cached_tokens >= 0),
    reasoning_tokens INTEGER NOT NULL DEFAULT 0 CHECK (reasoning_tokens >= 0),
    total_tokens INTEGER NOT NULL CHECK (total_tokens >= 0),
    price_id UUID NULL,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    credit_rate_snapshot BIGINT NOT NULL,
    input_microcredits BIGINT NOT NULL CHECK (input_microcredits >= 0),
    output_microcredits BIGINT NOT NULL CHECK (output_microcredits >= 0),
    total_microcredits BIGINT NOT NULL CHECK (total_microcredits >= 0),
    token_source TEXT NOT NULL CHECK (token_source IN ('provider', 'tokenizer', 'estimated')),
    billing_status TEXT NOT NULL CHECK (billing_status IN ('pending', 'settled', 'released', 'failed', 'shortfall')),
    status TEXT NOT NULL CHECK (status IN ('success', 'failed', 'cancelled')),
    error_message TEXT NULL,
    hold_id UUID NULL,
    occurred_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_usage_tenant_time_idx ON mofa_usage_record (tenant_id, occurred_at DESC);
CREATE INDEX IF NOT EXISTS mofa_usage_user_time_idx ON mofa_usage_record (tenant_id, user_id, occurred_at DESC);
CREATE INDEX IF NOT EXISTS mofa_usage_model_time_idx ON mofa_usage_record (tenant_id, model, occurred_at DESC);
CREATE INDEX IF NOT EXISTS mofa_usage_status_idx ON mofa_usage_record (tenant_id, billing_status);

CREATE TABLE IF NOT EXISTS mofa_budget (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    scope_type TEXT NOT NULL CHECK (scope_type IN ('tenant', 'user', 'agent', 'session')),
    scope_id TEXT NOT NULL,
    period TEXT NOT NULL CHECK (period IN ('session', 'daily', 'monthly')),
    max_microcredits BIGINT NULL CHECK (max_microcredits IS NULL OR max_microcredits >= 0),
    max_tokens BIGINT NULL CHECK (max_tokens IS NULL OR max_tokens >= 0),
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, scope_type, scope_id, period),
    CHECK (max_microcredits IS NOT NULL OR max_tokens IS NOT NULL)
);

CREATE INDEX IF NOT EXISTS mofa_budget_tenant_idx ON mofa_budget (tenant_id, enabled);
