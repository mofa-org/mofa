-- Plans, subscriptions, statements and invoice lines.

CREATE TABLE IF NOT EXISTS mofa_plan (
    id UUID PRIMARY KEY,
    code TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    price_minor BIGINT NOT NULL CHECK (price_minor >= 0),
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    period TEXT NOT NULL CHECK (period IN ('monthly', 'yearly')),
    included_microcredits BIGINT NOT NULL CHECK (included_microcredits >= 0),
    overage_allowed BOOLEAN NOT NULL DEFAULT FALSE,
    quota_limits JSONB NULL,
    features JSONB NULL,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS mofa_subscription (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    user_id UUID NULL,
    plan_id UUID NOT NULL REFERENCES mofa_plan(id),
    status TEXT NOT NULL CHECK (status IN ('active', 'past_due', 'canceled', 'expired')),
    current_period_start TIMESTAMPTZ NOT NULL,
    current_period_end TIMESTAMPTZ NOT NULL,
    auto_renew BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_subscription_tenant_idx ON mofa_subscription (tenant_id, status);

CREATE TABLE IF NOT EXISTS mofa_billing_statement (
    id UUID PRIMARY KEY,
    statement_no TEXT NOT NULL UNIQUE,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    user_id UUID NULL,
    period_start TIMESTAMPTZ NOT NULL,
    period_end TIMESTAMPTZ NOT NULL,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    opening_microcredits BIGINT NOT NULL,
    granted_microcredits BIGINT NOT NULL,
    topup_microcredits BIGINT NOT NULL,
    consumed_microcredits BIGINT NOT NULL,
    refunded_microcredits BIGINT NOT NULL,
    closing_microcredits BIGINT NOT NULL,
    overage_amount_minor BIGINT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('draft', 'issued', 'paid', 'void')),
    issued_at TIMESTAMPTZ NULL,
    due_at TIMESTAMPTZ NULL,
    paid_at TIMESTAMPTZ NULL,
    voided_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    CHECK (period_end > period_start)
);

CREATE INDEX IF NOT EXISTS mofa_statement_tenant_idx ON mofa_billing_statement (tenant_id, created_at DESC);

CREATE TABLE IF NOT EXISTS mofa_invoice_line (
    id UUID PRIMARY KEY,
    statement_id UUID NOT NULL REFERENCES mofa_billing_statement(id) ON DELETE CASCADE,
    line_type TEXT NOT NULL,
    description TEXT NOT NULL,
    quantity BIGINT NOT NULL DEFAULT 0,
    unit TEXT NOT NULL DEFAULT 'unit',
    amount_microcredits BIGINT NOT NULL DEFAULT 0,
    amount_minor BIGINT NOT NULL DEFAULT 0,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    ref_id TEXT NULL,
    detail JSONB NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_invoice_line_statement_idx ON mofa_invoice_line (statement_id);
