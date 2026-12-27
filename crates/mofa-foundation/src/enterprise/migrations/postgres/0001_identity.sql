-- Enterprise identity, authentication and audit tables.

CREATE TABLE IF NOT EXISTS mofa_tenant (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    slug TEXT NOT NULL UNIQUE,
    status TEXT NOT NULL CHECK (status IN ('active', 'suspended')),
    billing_currency CHAR(3) NOT NULL CHECK (billing_currency IN ('USD', 'CNY')),
    billing_mode TEXT NOT NULL CHECK (billing_mode IN ('user_prepaid', 'user_then_tenant', 'tenant_pool')),
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS mofa_user (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    email TEXT NOT NULL,
    display_name TEXT NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('platform_admin', 'tenant_admin', 'member')),
    status TEXT NOT NULL CHECK (status IN ('active', 'disabled')),
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, email)
);

CREATE INDEX IF NOT EXISTS mofa_user_tenant_idx ON mofa_user (tenant_id, created_at);

CREATE TABLE IF NOT EXISTS mofa_api_key (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    user_id UUID NULL REFERENCES mofa_user(id),
    name TEXT NOT NULL,
    key_prefix TEXT NOT NULL UNIQUE,
    key_hash TEXT NOT NULL UNIQUE,
    scopes TEXT[] NOT NULL DEFAULT '{}',
    status TEXT NOT NULL CHECK (status IN ('active', 'revoked', 'expired')),
    expires_at TIMESTAMPTZ NULL,
    last_used_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ NULL
);

CREATE INDEX IF NOT EXISTS mofa_api_key_tenant_idx ON mofa_api_key (tenant_id, created_at);

CREATE TABLE IF NOT EXISTS mofa_audit_log (
    id BIGSERIAL PRIMARY KEY,
    tenant_id UUID NULL,
    actor_type TEXT NOT NULL,
    actor_id UUID NULL,
    action TEXT NOT NULL,
    resource_type TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    request_id TEXT NULL,
    ip TEXT NULL,
    detail JSONB NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_audit_log_tenant_idx ON mofa_audit_log (tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS mofa_audit_log_resource_idx ON mofa_audit_log (resource_type, resource_id);
