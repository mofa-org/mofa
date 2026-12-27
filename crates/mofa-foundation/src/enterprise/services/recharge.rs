//! Recharge packages, order creation, payment callbacks and reconciliation.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Duration, Utc};
use mofa_kernel::enterprise::{
    ApplyCreditRequest, ChannelPaymentStatus, CreatePaymentRequest, CreditOwnerType, CreditPackage,
    EnterpriseError, EnterpriseResult, EnterpriseStore, LedgerType, OrderStatus, PaymentChannel,
    PaymentChannelKind, PaymentChannelSetting, PaymentIntent, PaymentRefund, PaymentTransaction,
    PaymentWebhookEvent, RechargeOrder, RefundRequest, RefundStatus,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::random_hex;

/// Outcome of processing a payment webhook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[non_exhaustive]
pub enum WebhookOutcome {
    /// Payment succeeded and the order is credited.
    Processed {
        /// Updated order.
        order: RechargeOrder,
        /// Whether this notification replayed an already processed payment.
        duplicate_payment: bool,
    },
    /// The event was already processed; no state changed.
    Duplicate {
        /// Merchant order number.
        order_no: String,
    },
    /// Verified notification that does not represent a completed payment.
    Ignored {
        /// Merchant order number.
        order_no: String,
        /// Why the event was ignored.
        reason: String,
    },
}

/// Result of creating a recharge order and its payment intent.
#[derive(Debug, Clone)]
pub struct RechargeCheckout {
    /// Persisted order.
    pub order: RechargeOrder,
    /// Payment intent from the channel (absent on idempotent replay).
    pub intent: Option<PaymentIntent>,
    /// Whether an existing order was returned instead of creating a new one.
    pub replayed: bool,
}

/// Service coordinating recharge orders, payment channels and webhooks.
#[derive(Clone)]
pub struct RechargeService {
    store: Arc<dyn EnterpriseStore>,
    channels: HashMap<PaymentChannelKind, Arc<dyn PaymentChannel>>,
}

impl RechargeService {
    /// Create a recharge service backed by `store`.
    pub fn new(store: Arc<dyn EnterpriseStore>) -> Self {
        Self {
            store,
            channels: HashMap::new(),
        }
    }

    /// Register a payment channel implementation.
    pub fn with_channel(mut self, channel: Arc<dyn PaymentChannel>) -> Self {
        self.channels.insert(channel.kind(), channel);
        self
    }

    /// Register a payment channel on a mutable service.
    pub fn register_channel(&mut self, channel: Arc<dyn PaymentChannel>) {
        self.channels.insert(channel.kind(), channel);
    }

    /// Whether a channel implementation is registered.
    pub fn has_channel(&self, kind: PaymentChannelKind) -> bool {
        self.channels.contains_key(&kind)
    }

    fn channel(&self, kind: PaymentChannelKind) -> EnterpriseResult<Arc<dyn PaymentChannel>> {
        self.channels.get(&kind).cloned().ok_or_else(|| {
            EnterpriseError::Payment(format!(
                "payment channel {} is not configured",
                kind.as_str()
            ))
        })
    }

    // ── Packages ────────────────────────────────────────────────────────────

    /// Create a credit package.
    pub async fn create_package(&self, package: &CreditPackage) -> EnterpriseResult<()> {
        if package.name.trim().is_empty() {
            return Err(EnterpriseError::InvalidInput(
                "package name must not be empty".to_string(),
            ));
        }
        if package.price_minor <= 0
            || package.base_microcredits <= 0
            || package.bonus_microcredits < 0
        {
            return Err(EnterpriseError::InvalidInput(
                "package price and base credits must be positive".to_string(),
            ));
        }
        self.store.create_credit_package(package).await
    }

    /// List credit packages, optionally only enabled ones.
    pub async fn list_packages(&self, enabled_only: bool) -> EnterpriseResult<Vec<CreditPackage>> {
        self.store.list_credit_packages(enabled_only).await
    }

    /// Fetch a package.
    pub async fn get_package(&self, id: Uuid) -> EnterpriseResult<CreditPackage> {
        self.store
            .get_credit_package(id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("credit package {id}")))
    }

    /// Update a package.
    pub async fn update_package(&self, package: &CreditPackage) -> EnterpriseResult<()> {
        self.store.update_credit_package(package).await
    }

    // ── Orders ──────────────────────────────────────────────────────────────

    /// Create a recharge order for a package and request a payment intent.
    ///
    /// When `idempotency_key` matches an existing order of the same tenant the
    /// existing order is returned without contacting the channel again.
    pub async fn create_order(
        &self,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        package_id: Uuid,
        channel: PaymentChannelKind,
        idempotency_key: Option<String>,
        notify_url: impl Into<String>,
    ) -> EnterpriseResult<RechargeCheckout> {
        let notify_url = notify_url.into();
        if let Some(key) = idempotency_key.as_deref() {
            if key.trim().is_empty() {
                return Err(EnterpriseError::InvalidInput(
                    "idempotency_key must not be blank".to_string(),
                ));
            }
            if let Some(existing) = self
                .store
                .get_recharge_order_by_idempotency_key(key)
                .await?
            {
                if existing.tenant_id != tenant_id {
                    return Err(EnterpriseError::IdempotencyConflict(
                        "idempotency key belongs to another tenant".to_string(),
                    ));
                }
                return Ok(RechargeCheckout {
                    order: existing,
                    intent: None,
                    replayed: true,
                });
            }
        }

        let tenant = self
            .store
            .get_tenant(tenant_id)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("tenant {tenant_id}")))?;
        if tenant.status != mofa_kernel::enterprise::TenantStatus::Active {
            return Err(EnterpriseError::Forbidden(
                "tenant is not active".to_string(),
            ));
        }
        if let Some(uid) = user_id {
            let user = self
                .store
                .get_user(uid)
                .await?
                .ok_or_else(|| EnterpriseError::NotFound(format!("user {uid}")))?;
            if user.tenant_id != tenant_id {
                return Err(EnterpriseError::Forbidden(
                    "user belongs to a different tenant".to_string(),
                ));
            }
            if user.status != mofa_kernel::enterprise::UserStatus::Active {
                return Err(EnterpriseError::Forbidden("user is disabled".to_string()));
            }
        }

        let package = self.get_package(package_id).await?;
        if !package.enabled {
            return Err(EnterpriseError::InvalidInput(
                "credit package is disabled".to_string(),
            ));
        }
        if package.currency != tenant.billing_currency {
            return Err(EnterpriseError::InvalidInput(format!(
                "package currency {} does not match tenant billing currency {}",
                package.currency, tenant.billing_currency
            )));
        }

        // Fail fast if the channel is not available.
        let channel_impl = self.channel(channel)?;

        let now = Utc::now();
        let expires_at = now + Duration::minutes(15);
        let order_no = format!(
            "RCH-{}-{}",
            now.timestamp_millis(),
            random_hex(4).to_uppercase()
        );
        let mut order = RechargeOrder {
            id: Uuid::now_v7(),
            order_no: order_no.clone(),
            tenant_id,
            user_id,
            package_id: Some(package.id),
            currency: package.currency,
            amount_minor: package.price_minor,
            base_microcredits: package.base_microcredits,
            bonus_microcredits: package.bonus_microcredits,
            channel,
            status: OrderStatus::Pending,
            idempotency_key: idempotency_key.clone(),
            channel_txn_id: None,
            qr_code: None,
            paid_at: None,
            expires_at,
            created_at: now,
            updated_at: now,
        };

        if let Err(err) = self.store.create_recharge_order(&order).await {
            // Concurrent request with the same idempotency key: return the winner.
            if matches!(err, EnterpriseError::AlreadyExists(_))
                && let Some(key) = idempotency_key.as_deref()
                && let Some(existing) = self
                    .store
                    .get_recharge_order_by_idempotency_key(key)
                    .await?
            {
                if existing.tenant_id != tenant_id {
                    return Err(EnterpriseError::IdempotencyConflict(
                        "idempotency key belongs to another tenant".to_string(),
                    ));
                }
                return Ok(RechargeCheckout {
                    order: existing,
                    intent: None,
                    replayed: true,
                });
            }
            return Err(err);
        }

        let request = CreatePaymentRequest {
            order_no: order.order_no.clone(),
            subject: format!("MoFA credits - {}", package.name),
            amount_minor: order.amount_minor,
            currency: order.currency,
            notify_url,
            expires_at: order.expires_at,
        };
        match channel_impl.create_payment(&request).await {
            Ok(intent) => {
                order.qr_code = intent.qr_code.clone().or_else(|| intent.pay_url.clone());
                order.channel_txn_id = intent.channel_txn_id.clone();
                order.updated_at = Utc::now();
                self.store.update_recharge_order(&order).await?;
                Ok(RechargeCheckout {
                    order,
                    intent: Some(intent),
                    replayed: false,
                })
            }
            Err(err) => {
                order.status = OrderStatus::Failed;
                order.updated_at = Utc::now();
                let _ = self.store.update_recharge_order(&order).await;
                Err(err.into())
            }
        }
    }

    /// Fetch an order by order number.
    pub async fn get_order(&self, order_no: &str) -> EnterpriseResult<RechargeOrder> {
        self.store
            .get_recharge_order_by_no(order_no)
            .await?
            .ok_or_else(|| EnterpriseError::NotFound(format!("recharge order {order_no}")))
    }

    /// List recharge orders of a tenant.
    pub async fn list_orders(
        &self,
        tenant_id: Uuid,
        limit: i64,
        offset: i64,
    ) -> EnterpriseResult<Vec<RechargeOrder>> {
        self.store
            .list_recharge_orders(tenant_id, limit, offset)
            .await
    }

    // ── Webhooks / reconciliation ───────────────────────────────────────────

    /// Verify and process a payment channel webhook.
    ///
    /// Replays are deduplicated both by provider event ID and by the credit
    /// idempotency key `recharge:{order_no}`.
    pub async fn handle_webhook(
        &self,
        kind: PaymentChannelKind,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> EnterpriseResult<WebhookOutcome> {
        let channel = self.channel(kind)?;
        let event = channel.verify_callback(headers, body)?;
        let now = Utc::now();
        let record = PaymentWebhookEvent {
            id: Uuid::now_v7(),
            channel: kind,
            provider_event_id: event.provider_event_id.clone(),
            event_type: Some("payment".to_string()),
            payload: Some(event.raw.clone()),
            processed: false,
            processed_at: None,
            created_at: now,
        };
        let is_new = self.store.record_webhook_event(&record).await?;

        let order = self.get_order(&event.order_no).await?;
        if order.channel != kind {
            return Err(EnterpriseError::InvalidInput(format!(
                "callback channel {} does not match order channel {}",
                kind.as_str(),
                order.channel.as_str()
            )));
        }
        if !is_new && order.status == OrderStatus::Paid {
            return Ok(WebhookOutcome::Duplicate {
                order_no: order.order_no,
            });
        }
        if event.amount_minor != order.amount_minor {
            return Err(EnterpriseError::InvalidInput(format!(
                "payment amount mismatch: expected {}, got {}",
                order.amount_minor, event.amount_minor
            )));
        }
        if event.currency != order.currency {
            return Err(EnterpriseError::InvalidInput(format!(
                "payment currency mismatch: expected {}, got {}",
                order.currency, event.currency
            )));
        }
        if !event.paid {
            self.store
                .mark_webhook_processed(record.id, Utc::now())
                .await?;
            return Ok(WebhookOutcome::Ignored {
                order_no: order.order_no,
                reason: "notification does not represent a successful payment".to_string(),
            });
        }

        let (order, duplicate_payment) = self
            .complete_paid_order(
                &event.order_no,
                &event.channel_txn_id,
                Some(event.raw.clone()),
                "payment_webhook",
            )
            .await?;
        self.store
            .mark_webhook_processed(record.id, Utc::now())
            .await?;
        Ok(WebhookOutcome::Processed {
            order,
            duplicate_payment,
        })
    }

    /// Query the channel and reconcile a pending order.
    pub async fn reconcile_order(&self, order_no: &str) -> EnterpriseResult<RechargeOrder> {
        let mut order = self.get_order(order_no).await?;
        if matches!(
            order.status,
            OrderStatus::Paid | OrderStatus::Refunded | OrderStatus::Refunding
        ) {
            return Ok(order);
        }
        let channel = self.channel(order.channel)?;
        let queried = channel.query_payment(order_no).await?;
        match queried.status {
            ChannelPaymentStatus::Paid => {
                if let Some(amount) = queried.amount_minor
                    && amount != order.amount_minor
                {
                    return Err(EnterpriseError::InvalidInput(format!(
                        "queried amount {amount} does not match order amount {}",
                        order.amount_minor
                    )));
                }
                if let Some(currency) = queried.currency
                    && currency != order.currency
                {
                    return Err(EnterpriseError::InvalidInput(format!(
                        "queried currency {currency} does not match order currency {}",
                        order.currency
                    )));
                }
                let txn_id = queried
                    .channel_txn_id
                    .unwrap_or_else(|| format!("query:{order_no}"));
                let (updated, _) = self
                    .complete_paid_order(
                        order_no,
                        &txn_id,
                        queried
                            .raw
                            .or(Some(serde_json::json!({ "source": "query" }))),
                        "reconcile",
                    )
                    .await?;
                Ok(updated)
            }
            ChannelPaymentStatus::Closed => {
                if order.status == OrderStatus::Pending {
                    order.status = OrderStatus::Expired;
                    order.updated_at = Utc::now();
                    self.store.update_recharge_order(&order).await?;
                }
                Ok(order)
            }
            ChannelPaymentStatus::Pending | ChannelPaymentStatus::Unknown => Ok(order),
            _ => Ok(order),
        }
    }

    /// Expire a pending order whose expiry time has passed, closing it at the
    /// channel when possible.
    pub async fn expire_order(&self, order_no: &str) -> EnterpriseResult<RechargeOrder> {
        let mut order = self.get_order(order_no).await?;
        if order.status != OrderStatus::Pending || Utc::now() < order.expires_at {
            return Ok(order);
        }
        if let Some(channel) = self.channels.get(&order.channel) {
            let _ = channel.close_payment(order_no).await;
        }
        order.status = OrderStatus::Expired;
        order.updated_at = Utc::now();
        self.store.update_recharge_order(&order).await?;
        Ok(order)
    }

    async fn complete_paid_order(
        &self,
        order_no: &str,
        channel_txn_id: &str,
        raw_notify: Option<serde_json::Value>,
        actor: &str,
    ) -> EnterpriseResult<(RechargeOrder, bool)> {
        let mut order = self.get_order(order_no).await?;
        if matches!(order.status, OrderStatus::Refunding | OrderStatus::Refunded) {
            return Err(EnterpriseError::InvalidInput(format!(
                "order {order_no} is already {}",
                order.status.as_str()
            )));
        }
        let already_paid = order.status == OrderStatus::Paid;
        let now = Utc::now();
        if !already_paid {
            order.status = OrderStatus::Paid;
            order.channel_txn_id = Some(channel_txn_id.to_string());
            order.paid_at = Some(now);
            order.updated_at = now;
            self.store.update_recharge_order(&order).await?;
        }

        let new_transaction = self
            .store
            .record_payment_transaction(&PaymentTransaction {
                id: Uuid::now_v7(),
                order_id: order.id,
                channel: order.channel,
                channel_txn_id: channel_txn_id.to_string(),
                amount_minor: order.amount_minor,
                currency: order.currency,
                status: "success".to_string(),
                raw_notify,
                created_at: now,
            })
            .await?;

        let credits = order.total_microcredits();
        if credits > 0 {
            let (owner_type, owner_id) = match order.user_id {
                Some(uid) => (CreditOwnerType::User, uid),
                None => (CreditOwnerType::Tenant, order.tenant_id),
            };
            self.store
                .apply_credit(&ApplyCreditRequest {
                    owner_type,
                    owner_id,
                    tenant_id: order.tenant_id,
                    amount_microcredits: credits,
                    tx_type: LedgerType::Topup,
                    ref_type: Some("recharge_order".to_string()),
                    ref_id: Some(order.order_no.clone()),
                    idempotency_key: format!("recharge:{}", order.order_no),
                    operator_id: Some(actor.to_string()),
                    note: Some(format!(
                        "recharge order {} ({} {})",
                        order.order_no, order.amount_minor, order.currency
                    )),
                })
                .await?;
        }
        Ok((order, already_paid || !new_transaction))
    }

    // ── Refunds ─────────────────────────────────────────────────────────────

    /// Refund a paid order (full when `amount_minor` is `None`) and reverse the
    /// corresponding credits.
    pub async fn refund_order(
        &self,
        order_no: &str,
        amount_minor: Option<i64>,
        reason: Option<String>,
    ) -> EnterpriseResult<PaymentRefund> {
        let mut order = self.get_order(order_no).await?;
        if order.status == OrderStatus::Refunding {
            return Err(EnterpriseError::InvalidInput(
                "a refund is already in progress for this order".to_string(),
            ));
        }
        if order.status != OrderStatus::Paid {
            return Err(EnterpriseError::InvalidInput(format!(
                "only paid orders can be refunded (current status: {})",
                order.status.as_str()
            )));
        }
        let channel = self.channel(order.channel)?;
        let refunds = self.store.list_refunds(order.id).await?;
        let already_refunded: i64 = refunds
            .iter()
            .filter(|r| r.status == RefundStatus::Success)
            .map(|r| r.amount_minor)
            .sum();
        let refundable = order.amount_minor.saturating_sub(already_refunded);
        if refundable <= 0 {
            order.status = OrderStatus::Refunded;
            order.updated_at = Utc::now();
            self.store.update_recharge_order(&order).await?;
            return Err(EnterpriseError::InvalidInput(
                "order has already been fully refunded".to_string(),
            ));
        }
        let amount = amount_minor.unwrap_or(refundable);
        if amount <= 0 || amount > refundable {
            return Err(EnterpriseError::InvalidInput(format!(
                "invalid refund amount {amount} (refundable: {refundable})"
            )));
        }

        let total_credits = order.total_microcredits();
        let microcredits_to_reverse = if amount == order.amount_minor {
            total_credits
        } else {
            ((total_credits as i128) * (amount as i128) / (order.amount_minor as i128))
                .try_into()
                .unwrap_or(total_credits)
        };

        let now = Utc::now();
        let refund_no = format!("REF-{}-{}", order.order_no, random_hex(4).to_uppercase());
        let mut refund = PaymentRefund {
            id: Uuid::now_v7(),
            refund_no: refund_no.clone(),
            order_id: order.id,
            tenant_id: order.tenant_id,
            amount_minor: amount,
            microcredits_to_reverse,
            currency: order.currency,
            channel_refund_id: None,
            status: RefundStatus::Pending,
            reason: reason.clone(),
            created_at: now,
            updated_at: now,
        };
        self.store.create_refund(&refund).await?;
        order.status = OrderStatus::Refunding;
        order.updated_at = now;
        self.store.update_recharge_order(&order).await?;

        let result = channel
            .refund(&RefundRequest {
                order_no: order.order_no.clone(),
                refund_no: refund_no.clone(),
                amount_minor: amount,
                total_amount_minor: order.amount_minor,
                reason,
            })
            .await;
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                refund.status = RefundStatus::Failed;
                refund.updated_at = Utc::now();
                let _ = self.store.update_refund(&refund).await;
                order.status = OrderStatus::Paid;
                order.updated_at = Utc::now();
                let _ = self.store.update_recharge_order(&order).await;
                return Err(err.into());
            }
        };
        refund.channel_refund_id = result.channel_refund_id;
        refund.status = result.status;
        refund.updated_at = Utc::now();
        self.store.update_refund(&refund).await?;

        match refund.status {
            RefundStatus::Success => {
                if microcredits_to_reverse > 0 {
                    let (owner_type, owner_id) = match order.user_id {
                        Some(uid) => (CreditOwnerType::User, uid),
                        None => (CreditOwnerType::Tenant, order.tenant_id),
                    };
                    self.store
                        .apply_credit(&ApplyCreditRequest {
                            owner_type,
                            owner_id,
                            tenant_id: order.tenant_id,
                            amount_microcredits: -microcredits_to_reverse,
                            tx_type: LedgerType::Refund,
                            ref_type: Some("payment_refund".to_string()),
                            ref_id: Some(refund.refund_no.clone()),
                            idempotency_key: format!("refund:{}", refund.refund_no),
                            operator_id: Some("refund_service".to_string()),
                            note: Some(format!("refund for order {}", order.order_no)),
                        })
                        .await?;
                }
                let total_refunded = already_refunded + amount;
                order.status = if total_refunded >= order.amount_minor {
                    OrderStatus::Refunded
                } else {
                    OrderStatus::Paid
                };
                order.updated_at = Utc::now();
                self.store.update_recharge_order(&order).await?;
            }
            RefundStatus::Pending => {
                // Order remains Refunding until the channel settles the refund.
            }
            RefundStatus::Failed => {
                order.status = OrderStatus::Paid;
                order.updated_at = Utc::now();
                self.store.update_recharge_order(&order).await?;
            }
            _ => {}
        }
        Ok(refund)
    }

    /// List refunds of an order.
    pub async fn list_refunds(&self, order_no: &str) -> EnterpriseResult<Vec<PaymentRefund>> {
        let order = self.get_order(order_no).await?;
        self.store.list_refunds(order.id).await
    }

    /// Upsert a non-secret payment channel setting.
    pub async fn save_channel_setting(
        &self,
        setting: &PaymentChannelSetting,
    ) -> EnterpriseResult<()> {
        self.store.upsert_payment_channel_setting(setting).await
    }

    /// List non-secret payment channel settings.
    pub async fn list_channel_settings(&self) -> EnterpriseResult<Vec<PaymentChannelSetting>> {
        self.store.list_payment_channel_settings().await
    }
}
