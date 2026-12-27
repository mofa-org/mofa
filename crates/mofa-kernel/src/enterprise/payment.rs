//! Payment channel contract shared by all payment integrations.
//!
//! Concrete channels (Alipay, WeChat Pay) live in `mofa-foundation`.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

use super::error::EnterpriseError;
use super::money::Currency;
use super::types::{PaymentChannelKind, RefundStatus};

/// Request to create a payment intent at a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatePaymentRequest {
    /// Merchant order number.
    pub order_no: String,
    /// Human readable subject.
    pub subject: String,
    /// Amount in fiat minor units.
    pub amount_minor: i64,
    /// Currency.
    pub currency: Currency,
    /// Asynchronous notification URL.
    pub notify_url: String,
    /// Expiry timestamp.
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Result of creating a payment intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentIntent {
    /// QR code content (Alipay `qr_code`, WeChat `code_url`).
    pub qr_code: Option<String>,
    /// Optional redirect / payment URL.
    pub pay_url: Option<String>,
    /// Channel-side transaction identifier, if returned at creation.
    pub channel_txn_id: Option<String>,
    /// Raw channel response.
    pub raw: Option<Value>,
}

/// Status reported by a channel for an order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ChannelPaymentStatus {
    /// Payment succeeded.
    Paid,
    /// Payment still pending.
    Pending,
    /// Order was closed / expired at the channel.
    Closed,
    /// Unknown state.
    Unknown,
}

/// Result of querying an order at a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentQueryResult {
    /// Normalized status.
    pub status: ChannelPaymentStatus,
    /// Channel transaction ID, if known.
    pub channel_txn_id: Option<String>,
    /// Amount in fiat minor units, if reported.
    pub amount_minor: Option<i64>,
    /// Currency, if reported.
    pub currency: Option<Currency>,
    /// Raw channel response.
    pub raw: Option<Value>,
}

/// Request to refund an order at a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundRequest {
    /// Original merchant order number.
    pub order_no: String,
    /// Unique merchant refund number.
    pub refund_no: String,
    /// Amount to refund in fiat minor units.
    pub amount_minor: i64,
    /// Total paid amount of the original order in fiat minor units.
    pub total_amount_minor: i64,
    /// Refund reason.
    pub reason: Option<String>,
}

/// Result of a refund request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefundResult {
    /// Channel-side refund ID.
    pub channel_refund_id: Option<String>,
    /// Normalized refund status.
    pub status: RefundStatus,
    /// Raw channel response.
    pub raw: Option<Value>,
}

/// Normalized payment event extracted from a verified webhook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedPaymentEvent {
    /// Unique provider event identifier used for replay protection.
    pub provider_event_id: String,
    /// Merchant order number.
    pub order_no: String,
    /// Channel transaction ID.
    pub channel_txn_id: String,
    /// Paid amount in fiat minor units.
    pub amount_minor: i64,
    /// Currency.
    pub currency: Currency,
    /// Whether the event represents a successful payment.
    pub paid: bool,
    /// Raw event payload (may be decrypted).
    pub raw: Value,
}

/// Error returned by a payment channel implementation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PaymentChannelError {
    /// Invalid or missing channel configuration.
    #[error("payment config error: {0}")]
    Config(String),
    /// Signature verification failed.
    #[error("payment signature verification failed: {0}")]
    Signature(String),
    /// Callback payload could not be parsed or failed validation.
    #[error("invalid payment callback: {0}")]
    InvalidCallback(String),
    /// Channel returned an error or unexpected response.
    #[error("payment channel error: {0}")]
    Channel(String),
    /// HTTP transport failure.
    #[error("payment HTTP error: {0}")]
    Http(String),
}

impl From<PaymentChannelError> for EnterpriseError {
    fn from(value: PaymentChannelError) -> Self {
        EnterpriseError::Payment(value.to_string())
    }
}

/// Contract implemented by every payment channel.
#[async_trait]
pub trait PaymentChannel: Send + Sync {
    /// Which channel this implementation serves.
    fn kind(&self) -> PaymentChannelKind;

    /// Create a payment intent (QR code / URL) for an order.
    async fn create_payment(
        &self,
        request: &CreatePaymentRequest,
    ) -> Result<PaymentIntent, PaymentChannelError>;

    /// Query the channel for the current state of an order.
    async fn query_payment(
        &self,
        order_no: &str,
    ) -> Result<PaymentQueryResult, PaymentChannelError>;

    /// Request a refund (full or partial).
    async fn refund(&self, request: &RefundRequest) -> Result<RefundResult, PaymentChannelError>;

    /// Close an unpaid order at the channel.
    async fn close_payment(&self, order_no: &str) -> Result<(), PaymentChannelError>;

    /// Verify an asynchronous callback and extract a normalized payment event.
    fn verify_callback(
        &self,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<VerifiedPaymentEvent, PaymentChannelError>;
}
