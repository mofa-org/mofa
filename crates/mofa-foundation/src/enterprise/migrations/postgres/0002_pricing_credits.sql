-- Model pricing, currency conversion rates and credit accounts/ledger.

CREATE TABLE IF NOT EXISTS mofa_model_price (
    id UUID PRIMARY KEY,
    tenant_id UUID NULL REFERENCES mofa_tenant(id),
    provider TEXT NOT NULL,
    model_pattern TEXT NOT NULL,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    input_price_micros_per_1k BIGINT NOT NULL CHECK (input_price_micros_per_1k >= 0),
    output_price_micros_per_1k BIGINT NOT NULL CHECK (output_price_micros_per_1k >= 0),
    cached_input_price_micros_per_1k BIGINT NOT NULL DEFAULT 0 CHECK (cached_input_price_micros_per_1k >= 0),
    effective_from TIMESTAMPTZ NOT NULL,
    effective_to TIMESTAMPTZ NULL,
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    CHECK (effective_to IS NULL OR effective_to > effective_from)
);

CREATE UNIQUE INDEX IF NOT EXISTS mofa_model_price_scope_uidx
    ON mofa_model_price (
        COALESCE(tenant_id, '00000000-0000-0000-0000-000000000000'::uuid),
        provider,
        model_pattern,
        currency,
        effective_from
    );

CREATE INDEX IF NOT EXISTS mofa_model_price_lookup_idx
    ON mofa_model_price (provider, currency, enabled, effective_from);

CREATE TABLE IF NOT EXISTS mofa_credit_rate (
    id UUID PRIMARY KEY,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    microcredits_per_fiat_unit BIGINT NOT NULL CHECK (microcredits_per_fiat_unit > 0),
    effective_from TIMESTAMPTZ NOT NULL,
    effective_to TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (currency, effective_from),
    CHECK (effective_to IS NULL OR effective_to > effective_from)
);

CREATE TABLE IF NOT EXISTS mofa_credit_account (
    id UUID PRIMARY KEY,
    owner_type TEXT NOT NULL CHECK (owner_type IN ('tenant', 'user')),
    owner_id UUID NOT NULL,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    balance_microcredits BIGINT NOT NULL DEFAULT 0 CHECK (balance_microcredits >= 0),
    reserved_microcredits BIGINT NOT NULL DEFAULT 0 CHECK (reserved_microcredits >= 0),
    version BIGINT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (owner_type, owner_id),
    CHECK (reserved_microcredits <= balance_microcredits)
);

CREATE INDEX IF NOT EXISTS mofa_credit_account_tenant_idx ON mofa_credit_account (tenant_id);

CREATE TABLE IF NOT EXISTS mofa_credit_hold (
    id UUID PRIMARY KEY,
    request_id TEXT NOT NULL UNIQUE,
    account_id UUID NOT NULL REFERENCES mofa_credit_account(id),
    tenant_id UUID NOT NULL,
    user_id UUID NULL,
    owner_type TEXT NOT NULL CHECK (owner_type IN ('tenant', 'user')),
    owner_id UUID NOT NULL,
    estimated_microcredits BIGINT NOT NULL CHECK (estimated_microcredits >= 0),
    settled_microcredits BIGINT NULL,
    status TEXT NOT NULL CHECK (status IN ('held', 'settled', 'released', 'expired')),
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    settled_at TIMESTAMPTZ NULL
);

CREATE INDEX IF NOT EXISTS mofa_credit_hold_expiry_idx ON mofa_credit_hold (status, expires_at);
CREATE INDEX IF NOT EXISTS mofa_credit_hold_tenant_idx ON mofa_credit_hold (tenant_id, created_at DESC);

CREATE TABLE IF NOT EXISTS mofa_credit_transaction (
    id BIGSERIAL PRIMARY KEY,
    account_id UUID NOT NULL REFERENCES mofa_credit_account(id),
    tenant_id UUID NOT NULL,
    owner_type TEXT NOT NULL CHECK (owner_type IN ('tenant', 'user')),
    owner_id UUID NOT NULL,
    tx_type TEXT NOT NULL CHECK (tx_type IN ('grant', 'consume', 'topup', 'refund', 'adjust', 'expire', 'plan_grant', 'plan_expire')),
    amount_microcredits BIGINT NOT NULL,
    balance_after_microcredits BIGINT NOT NULL CHECK (balance_after_microcredits >= 0),
    ref_type TEXT NULL,
    ref_id TEXT NULL,
    idempotency_key TEXT NOT NULL UNIQUE,
    operator_id TEXT NULL,
    note TEXT NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_credit_tx_tenant_idx ON mofa_credit_transaction (tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS mofa_credit_tx_account_idx ON mofa_credit_transaction (account_id, created_at DESC);
CREATE INDEX IF NOT EXISTS mofa_credit_tx_type_idx ON mofa_credit_transaction (tenant_id, tx_type, created_at DESC);
