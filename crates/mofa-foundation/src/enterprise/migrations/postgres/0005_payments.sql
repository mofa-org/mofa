-- Credit packages, recharge orders, payment transactions, refunds and webhooks.

CREATE TABLE IF NOT EXISTS mofa_credit_package (
    id UUID PRIMARY KEY,
    name TEXT NOT NULL,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    price_minor BIGINT NOT NULL CHECK (price_minor > 0),
    base_microcredits BIGINT NOT NULL CHECK (base_microcredits > 0),
    bonus_microcredits BIGINT NOT NULL DEFAULT 0 CHECK (bonus_microcredits >= 0),
    enabled BOOLEAN NOT NULL DEFAULT TRUE,
    sort_order INTEGER NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS mofa_payment_channel (
    id UUID PRIMARY KEY,
    channel TEXT NOT NULL CHECK (channel IN ('alipay', 'wechat')),
    enabled BOOLEAN NOT NULL DEFAULT FALSE,
    sandbox BOOLEAN NOT NULL DEFAULT FALSE,
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    config JSONB NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    UNIQUE (channel, currency)
);

CREATE TABLE IF NOT EXISTS mofa_recharge_order (
    id UUID PRIMARY KEY,
    order_no TEXT NOT NULL UNIQUE,
    tenant_id UUID NOT NULL REFERENCES mofa_tenant(id),
    user_id UUID NULL,
    package_id UUID NULL REFERENCES mofa_credit_package(id),
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    amount_minor BIGINT NOT NULL CHECK (amount_minor > 0),
    base_microcredits BIGINT NOT NULL CHECK (base_microcredits >= 0),
    bonus_microcredits BIGINT NOT NULL DEFAULT 0 CHECK (bonus_microcredits >= 0),
    channel TEXT NOT NULL CHECK (channel IN ('alipay', 'wechat')),
    status TEXT NOT NULL CHECK (status IN ('pending', 'paid', 'failed', 'expired', 'refunding', 'refunded')),
    idempotency_key TEXT NULL UNIQUE,
    channel_txn_id TEXT NULL,
    qr_code TEXT NULL,
    paid_at TIMESTAMPTZ NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_recharge_order_tenant_idx ON mofa_recharge_order (tenant_id, created_at DESC);
CREATE INDEX IF NOT EXISTS mofa_recharge_order_expiry_idx ON mofa_recharge_order (status, expires_at);

CREATE TABLE IF NOT EXISTS mofa_payment_transaction (
    id UUID PRIMARY KEY,
    order_id UUID NOT NULL REFERENCES mofa_recharge_order(id),
    channel TEXT NOT NULL CHECK (channel IN ('alipay', 'wechat')),
    channel_txn_id TEXT NOT NULL UNIQUE,
    amount_minor BIGINT NOT NULL CHECK (amount_minor > 0),
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    status TEXT NOT NULL,
    raw_notify JSONB NULL,
    created_at TIMESTAMPTZ NOT NULL
);

CREATE TABLE IF NOT EXISTS mofa_payment_refund (
    id UUID PRIMARY KEY,
    refund_no TEXT NOT NULL UNIQUE,
    order_id UUID NOT NULL REFERENCES mofa_recharge_order(id),
    tenant_id UUID NOT NULL,
    amount_minor BIGINT NOT NULL CHECK (amount_minor > 0),
    microcredits_to_reverse BIGINT NOT NULL CHECK (microcredits_to_reverse >= 0),
    currency CHAR(3) NOT NULL CHECK (currency IN ('USD', 'CNY')),
    channel_refund_id TEXT NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'success', 'failed')),
    reason TEXT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS mofa_payment_refund_order_idx ON mofa_payment_refund (order_id);

CREATE TABLE IF NOT EXISTS mofa_payment_webhook_event (
    id UUID PRIMARY KEY,
    channel TEXT NOT NULL CHECK (channel IN ('alipay', 'wechat')),
    provider_event_id TEXT NOT NULL,
    event_type TEXT NULL,
    payload JSONB NULL,
    processed BOOLEAN NOT NULL DEFAULT FALSE,
    processed_at TIMESTAMPTZ NULL,
    created_at TIMESTAMPTZ NOT NULL,
    UNIQUE (channel, provider_event_id)
);
