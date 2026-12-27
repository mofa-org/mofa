//! Credit packages, recharge orders and payment persistence.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use mofa_kernel::enterprise::{
    CreditPackage, EnterpriseError, EnterpriseResult, OrderStatus, PaymentChannelKind,
    PaymentChannelSetting, PaymentRefund, PaymentStore, PaymentTransaction, PaymentWebhookEvent,
    RechargeOrder, RefundStatus,
};
use sqlx::Row;
use uuid::Uuid;

use super::{PostgresEnterpriseStore, map_db, parse_currency_str};

fn channel_from_str(value: &str) -> EnterpriseResult<PaymentChannelKind> {
    match value {
        "alipay" => Ok(PaymentChannelKind::Alipay),
        "wechat" => Ok(PaymentChannelKind::Wechat),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown payment channel: {value}"
        ))),
    }
}

fn order_status_from_str(value: &str) -> EnterpriseResult<OrderStatus> {
    match value {
        "pending" => Ok(OrderStatus::Pending),
        "paid" => Ok(OrderStatus::Paid),
        "failed" => Ok(OrderStatus::Failed),
        "expired" => Ok(OrderStatus::Expired),
        "refunding" => Ok(OrderStatus::Refunding),
        "refunded" => Ok(OrderStatus::Refunded),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown order status: {value}"
        ))),
    }
}

fn refund_status_from_str(value: &str) -> EnterpriseResult<RefundStatus> {
    match value {
        "pending" => Ok(RefundStatus::Pending),
        "success" => Ok(RefundStatus::Success),
        "failed" => Ok(RefundStatus::Failed),
        _ => Err(EnterpriseError::Storage(format!(
            "unknown refund status: {value}"
        ))),
    }
}

fn package_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<CreditPackage> {
    Ok(CreditPackage {
        id: row.try_get("id").map_err(map_db)?,
        name: row.try_get("name").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        price_minor: row.try_get("price_minor").map_err(map_db)?,
        base_microcredits: row.try_get("base_microcredits").map_err(map_db)?,
        bonus_microcredits: row.try_get("bonus_microcredits").map_err(map_db)?,
        enabled: row.try_get("enabled").map_err(map_db)?,
        sort_order: row.try_get("sort_order").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn order_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<RechargeOrder> {
    Ok(RechargeOrder {
        id: row.try_get("id").map_err(map_db)?,
        order_no: row.try_get("order_no").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        user_id: row.try_get("user_id").map_err(map_db)?,
        package_id: row.try_get("package_id").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        amount_minor: row.try_get("amount_minor").map_err(map_db)?,
        base_microcredits: row.try_get("base_microcredits").map_err(map_db)?,
        bonus_microcredits: row.try_get("bonus_microcredits").map_err(map_db)?,
        channel: channel_from_str(
            row.try_get::<String, _>("channel")
                .map_err(map_db)?
                .as_str(),
        )?,
        status: order_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        idempotency_key: row.try_get("idempotency_key").map_err(map_db)?,
        channel_txn_id: row.try_get("channel_txn_id").map_err(map_db)?,
        qr_code: row.try_get("qr_code").map_err(map_db)?,
        paid_at: row.try_get("paid_at").map_err(map_db)?,
        expires_at: row.try_get("expires_at").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn refund_from_row(row: &sqlx::postgres::PgRow) -> EnterpriseResult<PaymentRefund> {
    Ok(PaymentRefund {
        id: row.try_get("id").map_err(map_db)?,
        refund_no: row.try_get("refund_no").map_err(map_db)?,
        order_id: row.try_get("order_id").map_err(map_db)?,
        tenant_id: row.try_get("tenant_id").map_err(map_db)?,
        amount_minor: row.try_get("amount_minor").map_err(map_db)?,
        microcredits_to_reverse: row.try_get("microcredits_to_reverse").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        channel_refund_id: row.try_get("channel_refund_id").map_err(map_db)?,
        status: refund_status_from_str(
            row.try_get::<String, _>("status").map_err(map_db)?.as_str(),
        )?,
        reason: row.try_get("reason").map_err(map_db)?,
        created_at: row.try_get("created_at").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

fn channel_setting_from_row(
    row: &sqlx::postgres::PgRow,
) -> EnterpriseResult<PaymentChannelSetting> {
    Ok(PaymentChannelSetting {
        id: row.try_get("id").map_err(map_db)?,
        channel: channel_from_str(
            row.try_get::<String, _>("channel")
                .map_err(map_db)?
                .as_str(),
        )?,
        enabled: row.try_get("enabled").map_err(map_db)?,
        sandbox: row.try_get("sandbox").map_err(map_db)?,
        currency: parse_currency_str(
            row.try_get::<String, _>("currency")
                .map_err(map_db)?
                .as_str(),
        )?,
        config: row.try_get("config").map_err(map_db)?,
        updated_at: row.try_get("updated_at").map_err(map_db)?,
    })
}

#[async_trait]
impl PaymentStore for PostgresEnterpriseStore {
    async fn create_credit_package(&self, package: &CreditPackage) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_credit_package
                (id, name, currency, price_minor, base_microcredits, bonus_microcredits,
                 enabled, sort_order, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
        )
        .bind(package.id)
        .bind(&package.name)
        .bind(package.currency.code())
        .bind(package.price_minor)
        .bind(package.base_microcredits)
        .bind(package.bonus_microcredits)
        .bind(package.enabled)
        .bind(package.sort_order)
        .bind(package.created_at)
        .bind(package.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_credit_package(&self, id: Uuid) -> EnterpriseResult<Option<CreditPackage>> {
        let row = sqlx::query("SELECT * FROM mofa_credit_package WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(package_from_row).transpose()
    }

    async fn list_credit_packages(
        &self,
        enabled_only: bool,
    ) -> EnterpriseResult<Vec<CreditPackage>> {
        let rows = if enabled_only {
            sqlx::query(
                "SELECT * FROM mofa_credit_package WHERE enabled = TRUE ORDER BY sort_order, price_minor",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?
        } else {
            sqlx::query("SELECT * FROM mofa_credit_package ORDER BY sort_order, price_minor")
                .fetch_all(&self.pool)
                .await
                .map_err(map_db)?
        };
        rows.iter().map(package_from_row).collect()
    }

    async fn update_credit_package(&self, package: &CreditPackage) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_credit_package
             SET name = $2, currency = $3, price_minor = $4, base_microcredits = $5,
                 bonus_microcredits = $6, enabled = $7, sort_order = $8, updated_at = $9
             WHERE id = $1",
        )
        .bind(package.id)
        .bind(&package.name)
        .bind(package.currency.code())
        .bind(package.price_minor)
        .bind(package.base_microcredits)
        .bind(package.bonus_microcredits)
        .bind(package.enabled)
        .bind(package.sort_order)
        .bind(package.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!(
                "credit package {}",
                package.id
            )));
        }
        Ok(())
    }

    async fn create_recharge_order(&self, order: &RechargeOrder) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_recharge_order
                (id, order_no, tenant_id, user_id, package_id, currency, amount_minor,
                 base_microcredits, bonus_microcredits, channel, status, idempotency_key,
                 channel_txn_id, qr_code, paid_at, expires_at, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18)",
        )
        .bind(order.id)
        .bind(&order.order_no)
        .bind(order.tenant_id)
        .bind(order.user_id)
        .bind(order.package_id)
        .bind(order.currency.code())
        .bind(order.amount_minor)
        .bind(order.base_microcredits)
        .bind(order.bonus_microcredits)
        .bind(order.channel.as_str())
        .bind(order.status.as_str())
        .bind(&order.idempotency_key)
        .bind(&order.channel_txn_id)
        .bind(&order.qr_code)
        .bind(order.paid_at)
        .bind(order.expires_at)
        .bind(order.created_at)
        .bind(order.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_recharge_order_by_no(
        &self,
        order_no: &str,
    ) -> EnterpriseResult<Option<RechargeOrder>> {
        let row = sqlx::query("SELECT * FROM mofa_recharge_order WHERE order_no = $1")
            .bind(order_no)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(order_from_row).transpose()
    }

    async fn get_recharge_order_by_idempotency_key(
        &self,
        key: &str,
    ) -> EnterpriseResult<Option<RechargeOrder>> {
        let row = sqlx::query("SELECT * FROM mofa_recharge_order WHERE idempotency_key = $1")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(order_from_row).transpose()
    }

    async fn list_recharge_orders(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<RechargeOrder>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_recharge_order WHERE tenant_id = $1
             ORDER BY created_at DESC LIMIT $2 OFFSET $3",
        )
        .bind(tenant_id)
        .bind(limit.clamp(1, 1000))
        .bind(offset.max(0))
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(order_from_row).collect()
    }

    async fn update_recharge_order(&self, order: &RechargeOrder) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_recharge_order
             SET status = $2, channel_txn_id = $3, qr_code = $4, paid_at = $5,
                 expires_at = $6, updated_at = $7
             WHERE id = $1",
        )
        .bind(order.id)
        .bind(order.status.as_str())
        .bind(&order.channel_txn_id)
        .bind(&order.qr_code)
        .bind(order.paid_at)
        .bind(order.expires_at)
        .bind(order.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!(
                "recharge order {}",
                order.id
            )));
        }
        Ok(())
    }

    async fn record_payment_transaction(&self, tx: &PaymentTransaction) -> EnterpriseResult<bool> {
        let result = sqlx::query(
            "INSERT INTO mofa_payment_transaction
                (id, order_id, channel, channel_txn_id, amount_minor, currency, status,
                 raw_notify, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (channel_txn_id) DO NOTHING",
        )
        .bind(tx.id)
        .bind(tx.order_id)
        .bind(tx.channel.as_str())
        .bind(&tx.channel_txn_id)
        .bind(tx.amount_minor)
        .bind(tx.currency.code())
        .bind(&tx.status)
        .bind(&tx.raw_notify)
        .bind(tx.created_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(result.rows_affected() > 0)
    }

    async fn record_webhook_event(&self, event: &PaymentWebhookEvent) -> EnterpriseResult<bool> {
        let result = sqlx::query(
            "INSERT INTO mofa_payment_webhook_event
                (id, channel, provider_event_id, event_type, payload, processed,
                 processed_at, created_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (channel, provider_event_id) DO NOTHING",
        )
        .bind(event.id)
        .bind(event.channel.as_str())
        .bind(&event.provider_event_id)
        .bind(&event.event_type)
        .bind(&event.payload)
        .bind(event.processed)
        .bind(event.processed_at)
        .bind(event.created_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(result.rows_affected() > 0)
    }

    async fn mark_webhook_processed(&self, id: Uuid, at: DateTime<Utc>) -> EnterpriseResult<()> {
        sqlx::query(
            "UPDATE mofa_payment_webhook_event SET processed = TRUE, processed_at = $2 WHERE id = $1",
        )
        .bind(id)
        .bind(at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn create_refund(&self, refund: &PaymentRefund) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_payment_refund
                (id, refund_no, order_id, tenant_id, amount_minor, microcredits_to_reverse,
                 currency, channel_refund_id, status, reason, created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(refund.id)
        .bind(&refund.refund_no)
        .bind(refund.order_id)
        .bind(refund.tenant_id)
        .bind(refund.amount_minor)
        .bind(refund.microcredits_to_reverse)
        .bind(refund.currency.code())
        .bind(&refund.channel_refund_id)
        .bind(refund.status.as_str())
        .bind(&refund.reason)
        .bind(refund.created_at)
        .bind(refund.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn get_refund(&self, id: Uuid) -> EnterpriseResult<Option<PaymentRefund>> {
        let row = sqlx::query("SELECT * FROM mofa_payment_refund WHERE id = $1")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(refund_from_row).transpose()
    }

    async fn get_refund_by_no(&self, refund_no: &str) -> EnterpriseResult<Option<PaymentRefund>> {
        let row = sqlx::query("SELECT * FROM mofa_payment_refund WHERE refund_no = $1")
            .bind(refund_no)
            .fetch_optional(&self.pool)
            .await
            .map_err(map_db)?;
        row.as_ref().map(refund_from_row).transpose()
    }

    async fn list_refunds(&self, order_id: Uuid) -> EnterpriseResult<Vec<PaymentRefund>> {
        let rows = sqlx::query(
            "SELECT * FROM mofa_payment_refund WHERE order_id = $1 ORDER BY created_at DESC",
        )
        .bind(order_id)
        .fetch_all(&self.pool)
        .await
        .map_err(map_db)?;
        rows.iter().map(refund_from_row).collect()
    }

    async fn update_refund(&self, refund: &PaymentRefund) -> EnterpriseResult<()> {
        let result = sqlx::query(
            "UPDATE mofa_payment_refund
             SET status = $2, channel_refund_id = $3, updated_at = $4
             WHERE id = $1",
        )
        .bind(refund.id)
        .bind(refund.status.as_str())
        .bind(&refund.channel_refund_id)
        .bind(refund.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        if result.rows_affected() == 0 {
            return Err(EnterpriseError::NotFound(format!("refund {}", refund.id)));
        }
        Ok(())
    }

    async fn upsert_payment_channel_setting(
        &self,
        setting: &PaymentChannelSetting,
    ) -> EnterpriseResult<()> {
        sqlx::query(
            "INSERT INTO mofa_payment_channel
                (id, channel, enabled, sandbox, currency, config, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (channel, currency) DO UPDATE
             SET enabled = EXCLUDED.enabled,
                 sandbox = EXCLUDED.sandbox,
                 config = EXCLUDED.config,
                 updated_at = EXCLUDED.updated_at",
        )
        .bind(setting.id)
        .bind(setting.channel.as_str())
        .bind(setting.enabled)
        .bind(setting.sandbox)
        .bind(setting.currency.code())
        .bind(&setting.config)
        .bind(setting.updated_at)
        .execute(&self.pool)
        .await
        .map_err(map_db)?;
        Ok(())
    }

    async fn list_payment_channel_settings(&self) -> EnterpriseResult<Vec<PaymentChannelSetting>> {
        let rows = sqlx::query("SELECT * FROM mofa_payment_channel ORDER BY channel, currency")
            .fetch_all(&self.pool)
            .await
            .map_err(map_db)?;
        rows.iter().map(channel_setting_from_row).collect()
    }
}
