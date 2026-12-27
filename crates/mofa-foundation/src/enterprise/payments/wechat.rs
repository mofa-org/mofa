//! WeChat Pay v3 Native payment channel.
//!
//! Requests are signed with `WECHATPAY2-SHA256-RSA2048`; callbacks are
//! verified against the WeChat platform public key and decrypted with
//! AES-256-GCM using the APIv3 key (loaded from environment variables only).

use std::collections::HashMap;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{FixedOffset, SecondsFormat, TimeZone, Utc};
use mofa_kernel::enterprise::{
    ChannelPaymentStatus, CreatePaymentRequest, Currency, EnterpriseError, PaymentChannel,
    PaymentChannelError, PaymentChannelKind, PaymentIntent, PaymentQueryResult, RefundRequest,
    RefundResult, RefundStatus, VerifiedPaymentEvent,
};
use rand::RngCore;
use serde_json::{Value, json};

use super::{env_secret, rsa_sign_sha256_b64, rsa_verify_sha256_b64};

const WECHAT_TIMEZONE_OFFSET_SECS: i32 = 8 * 3600;

/// Configuration for the WeChat Pay v3 channel.
#[derive(Debug, Clone)]
pub struct WechatPayConfig {
    /// Merchant ID (`mchid`).
    pub mch_id: String,
    /// App ID (`appid`).
    pub app_id: String,
    /// Merchant certificate serial number.
    pub mch_serial_no: String,
    /// Merchant private key (PEM) used to sign API requests.
    pub private_key_pem: String,
    /// WeChat platform public key (PEM) used to verify callbacks.
    pub platform_public_key_pem: String,
    /// 32-byte APIv3 key used to decrypt callback resources.
    pub api_v3_key: String,
    /// Asynchronous notification URL registered with WeChat Pay.
    pub notify_url: String,
    /// API base URL (defaults to `https://api.mch.weixin.qq.com`).
    pub api_base: String,
    /// Currency used for orders on this channel.
    pub currency: Currency,
}

impl WechatPayConfig {
    /// Create a configuration with the production API base and CNY currency.
    pub fn new(
        mch_id: impl Into<String>,
        app_id: impl Into<String>,
        mch_serial_no: impl Into<String>,
        private_key_pem: impl Into<String>,
        platform_public_key_pem: impl Into<String>,
        api_v3_key: impl Into<String>,
        notify_url: impl Into<String>,
    ) -> Self {
        Self {
            mch_id: mch_id.into(),
            app_id: app_id.into(),
            mch_serial_no: mch_serial_no.into(),
            private_key_pem: private_key_pem.into(),
            platform_public_key_pem: platform_public_key_pem.into(),
            api_v3_key: api_v3_key.into(),
            notify_url: notify_url.into(),
            api_base: "https://api.mch.weixin.qq.com".to_string(),
            currency: Currency::Cny,
        }
    }

    /// Override the API base URL (e.g. sandbox or a mock server).
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = base.into().trim_end_matches('/').to_string();
        self
    }

    /// Override the currency (defaults to CNY).
    pub fn with_currency(mut self, currency: Currency) -> Self {
        self.currency = currency;
        self
    }

    /// Load configuration from environment variables:
    /// `WECHAT_MCH_ID`, `WECHAT_APP_ID`, `WECHAT_MCH_SERIAL_NO`,
    /// `WECHAT_PRIVATE_KEY`/`WECHAT_PRIVATE_KEY_PATH`,
    /// `WECHAT_PLATFORM_PUBLIC_KEY`/`WECHAT_PLATFORM_PUBLIC_KEY_PATH`,
    /// `WECHAT_APIV3_KEY`, `WECHAT_NOTIFY_URL`, `WECHAT_API_BASE`,
    /// `WECHAT_CURRENCY`.
    ///
    /// Returns `Ok(None)` when `WECHAT_MCH_ID` is not configured.
    pub fn from_env() -> Result<Option<Self>, EnterpriseError> {
        let mch_id = match std::env::var("WECHAT_MCH_ID") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => return Ok(None),
        };
        let app_id = std::env::var("WECHAT_APP_ID")
            .map_err(|_| EnterpriseError::InvalidInput("WECHAT_APP_ID must be set".to_string()))?;
        let serial = std::env::var("WECHAT_MCH_SERIAL_NO").map_err(|_| {
            EnterpriseError::InvalidInput("WECHAT_MCH_SERIAL_NO must be set".to_string())
        })?;
        let private_key_pem = env_secret("WECHAT_PRIVATE_KEY", "WECHAT_PRIVATE_KEY_PATH")
            .ok_or_else(|| {
                EnterpriseError::InvalidInput(
                    "WECHAT_PRIVATE_KEY or WECHAT_PRIVATE_KEY_PATH must be set".to_string(),
                )
            })?;
        let platform_public_key_pem = env_secret(
            "WECHAT_PLATFORM_PUBLIC_KEY",
            "WECHAT_PLATFORM_PUBLIC_KEY_PATH",
        )
        .ok_or_else(|| {
            EnterpriseError::InvalidInput(
                "WECHAT_PLATFORM_PUBLIC_KEY or WECHAT_PLATFORM_PUBLIC_KEY_PATH must be set"
                    .to_string(),
            )
        })?;
        let api_v3_key = std::env::var("WECHAT_APIV3_KEY").map_err(|_| {
            EnterpriseError::InvalidInput("WECHAT_APIV3_KEY must be set".to_string())
        })?;
        let notify_url = std::env::var("WECHAT_NOTIFY_URL").unwrap_or_default();
        let mut config = Self::new(
            mch_id,
            app_id,
            serial,
            private_key_pem,
            platform_public_key_pem,
            api_v3_key,
            notify_url,
        );
        if let Ok(base) = std::env::var("WECHAT_API_BASE")
            && !base.trim().is_empty()
        {
            config.api_base = base.trim_end_matches('/').to_string();
        }
        if let Ok(currency) = std::env::var("WECHAT_CURRENCY")
            && !currency.trim().is_empty()
        {
            config.currency = Currency::parse(&currency)
                .map_err(|e| EnterpriseError::InvalidInput(e.to_string()))?;
        }
        Ok(Some(config))
    }
}

/// WeChat Pay v3 payment channel.
#[derive(Clone)]
pub struct WechatPayChannel {
    config: WechatPayConfig,
    client: reqwest::Client,
}

impl WechatPayChannel {
    /// Create a channel from configuration.
    pub fn new(config: WechatPayConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, client }
    }

    /// Create a channel with a custom HTTP client (useful for tests).
    pub fn with_client(config: WechatPayConfig, client: reqwest::Client) -> Self {
        Self { config, client }
    }

    /// Borrow the configuration.
    pub fn config(&self) -> &WechatPayConfig {
        &self.config
    }

    fn authorization_header(
        &self,
        method: &str,
        url_path: &str,
        body: &str,
    ) -> Result<String, PaymentChannelError> {
        let timestamp = Utc::now().timestamp();
        let nonce = random_nonce();
        let message = format!("{method}\n{url_path}\n{timestamp}\n{nonce}\n{body}\n");
        let signature = rsa_sign_sha256_b64(&self.config.private_key_pem, message.as_bytes())?;
        Ok(format!(
            "WECHATPAY2-SHA256-RSA2048 mchid=\"{}\",nonce_str=\"{}\",signature=\"{}\",timestamp=\"{}\",serial_no=\"{}\"",
            self.config.mch_id, nonce, signature, timestamp, self.config.mch_serial_no
        ))
    }

    async fn send(
        &self,
        method: &str,
        url_path: &str,
        body: Option<&Value>,
    ) -> Result<(reqwest::StatusCode, String), PaymentChannelError> {
        let body_string = body.map(|b| b.to_string()).unwrap_or_default();
        let authorization = self.authorization_header(method, url_path, &body_string)?;
        let url = format!("{}{}", self.config.api_base, url_path);
        let request = match method {
            "GET" => self.client.get(&url),
            "POST" => self.client.post(&url),
            other => {
                return Err(PaymentChannelError::Config(format!(
                    "unsupported HTTP method: {other}"
                )));
            }
        }
        .header("Authorization", authorization)
        .header("Accept", "application/json")
        .header("User-Agent", "mofa-enterprise/1.0");
        let request = if body.is_some() {
            request
                .header("Content-Type", "application/json")
                .body(body_string)
        } else {
            request
        };
        let response = request
            .send()
            .await
            .map_err(|e| PaymentChannelError::Http(e.to_string()))?;
        let status = response.status();
        let text = response
            .text()
            .await
            .map_err(|e| PaymentChannelError::Http(e.to_string()))?;
        if !status.is_success() {
            return Err(PaymentChannelError::Channel(format!(
                "wechat pay returned HTTP {status}: {text}"
            )));
        }
        Ok((status, text))
    }
}

#[async_trait]
impl PaymentChannel for WechatPayChannel {
    fn kind(&self) -> PaymentChannelKind {
        PaymentChannelKind::Wechat
    }

    async fn create_payment(
        &self,
        request: &CreatePaymentRequest,
    ) -> Result<PaymentIntent, PaymentChannelError> {
        let notify_url = if request.notify_url.trim().is_empty() {
            self.config.notify_url.clone()
        } else {
            request.notify_url.clone()
        };
        let offset = FixedOffset::east_opt(WECHAT_TIMEZONE_OFFSET_SECS)
            .unwrap_or_else(|| FixedOffset::east_opt(0).expect("zero offset is always valid"));
        let time_expire = request
            .expires_at
            .with_timezone(&offset)
            .to_rfc3339_opts(SecondsFormat::Secs, false);
        let body = json!({
            "appid": self.config.app_id,
            "mchid": self.config.mch_id,
            "description": request.subject,
            "out_trade_no": request.order_no,
            "time_expire": time_expire,
            "notify_url": notify_url,
            "amount": {
                "total": request.amount_minor,
                "currency": request.currency.code(),
            }
        });
        let (_, text) = self
            .send("POST", "/v3/pay/transactions/native", Some(&body))
            .await?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| PaymentChannelError::Channel(format!("invalid JSON response: {e}")))?;
        let code_url = json
            .get("code_url")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| {
                PaymentChannelError::Channel("wechat native response missing code_url".to_string())
            })?;
        Ok(PaymentIntent {
            qr_code: Some(code_url),
            pay_url: None,
            channel_txn_id: None,
            raw: Some(json),
        })
    }

    async fn query_payment(
        &self,
        order_no: &str,
    ) -> Result<PaymentQueryResult, PaymentChannelError> {
        let path = format!(
            "/v3/pay/transactions/out-trade-no/{}?mchid={}",
            urlencoding::encode(order_no),
            urlencoding::encode(&self.config.mch_id)
        );
        let (_, text) = self.send("GET", &path, None).await?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| PaymentChannelError::Channel(format!("invalid JSON response: {e}")))?;
        let status = match json
            .get("trade_state")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "SUCCESS" => ChannelPaymentStatus::Paid,
            "NOTPAY" | "USERPAYING" | "ACCEPT" => ChannelPaymentStatus::Pending,
            "CLOSED" | "REVOKED" | "PAYERROR" => ChannelPaymentStatus::Closed,
            _ => ChannelPaymentStatus::Unknown,
        };
        let amount_minor = json
            .get("amount")
            .and_then(|a| a.get("total"))
            .and_then(Value::as_i64);
        let currency = json
            .get("amount")
            .and_then(|a| a.get("currency"))
            .and_then(Value::as_str)
            .and_then(Currency::from_code);
        Ok(PaymentQueryResult {
            status,
            channel_txn_id: json
                .get("transaction_id")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            amount_minor,
            currency,
            raw: Some(json),
        })
    }

    async fn refund(&self, request: &RefundRequest) -> Result<RefundResult, PaymentChannelError> {
        let mut body = json!({
            "out_trade_no": request.order_no,
            "out_refund_no": request.refund_no,
            "amount": {
                "refund": request.amount_minor,
                "total": request.total_amount_minor,
                "currency": self.config.currency.code(),
            }
        });
        if let Some(reason) = &request.reason
            && !reason.trim().is_empty()
        {
            body["reason"] = Value::String(reason.clone());
        }
        let (_, text) = self
            .send("POST", "/v3/refund/domestic/refunds", Some(&body))
            .await?;
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| PaymentChannelError::Channel(format!("invalid JSON response: {e}")))?;
        let status = match json.get("status").and_then(Value::as_str).unwrap_or("") {
            "SUCCESS" => RefundStatus::Success,
            "PROCESSING" => RefundStatus::Pending,
            "CLOSED" | "ABNORMAL" => RefundStatus::Failed,
            _ => RefundStatus::Pending,
        };
        Ok(RefundResult {
            channel_refund_id: json
                .get("refund_id")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            status,
            raw: Some(json),
        })
    }

    async fn close_payment(&self, order_no: &str) -> Result<(), PaymentChannelError> {
        let path = format!(
            "/v3/pay/transactions/out-trade-no/{}/close",
            urlencoding::encode(order_no)
        );
        let body = json!({ "mchid": self.config.mch_id });
        self.send("POST", &path, Some(&body)).await?;
        Ok(())
    }

    fn verify_callback(
        &self,
        headers: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<VerifiedPaymentEvent, PaymentChannelError> {
        let header = |name: &str| -> Option<String> {
            headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.trim().to_string())
        };

        let timestamp = header("Wechatpay-Timestamp").ok_or_else(|| {
            PaymentChannelError::Signature("missing Wechatpay-Timestamp".to_string())
        })?;
        let nonce = header("Wechatpay-Nonce")
            .ok_or_else(|| PaymentChannelError::Signature("missing Wechatpay-Nonce".to_string()))?;
        let signature = header("Wechatpay-Signature").ok_or_else(|| {
            PaymentChannelError::Signature("missing Wechatpay-Signature".to_string())
        })?;
        let body_str = std::str::from_utf8(body)
            .map_err(|e| PaymentChannelError::InvalidCallback(format!("body is not UTF-8: {e}")))?;

        let message = format!("{timestamp}\n{nonce}\n{body_str}\n");
        rsa_verify_sha256_b64(
            &self.config.platform_public_key_pem,
            message.as_bytes(),
            &signature,
        )?;

        let envelope: Value = serde_json::from_str(body_str)
            .map_err(|e| PaymentChannelError::InvalidCallback(format!("invalid JSON: {e}")))?;
        let resource = envelope
            .get("resource")
            .ok_or_else(|| PaymentChannelError::InvalidCallback("missing resource".to_string()))?;
        let algorithm = resource
            .get("algorithm")
            .and_then(Value::as_str)
            .unwrap_or("AEAD_AES_256_GCM");
        if algorithm != "AEAD_AES_256_GCM" {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "unsupported encryption algorithm: {algorithm}"
            )));
        }
        let ciphertext_b64 = resource
            .get("ciphertext")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PaymentChannelError::InvalidCallback("missing resource.ciphertext".to_string())
            })?;
        let resource_nonce = resource
            .get("nonce")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PaymentChannelError::InvalidCallback("missing resource.nonce".to_string())
            })?;
        let associated_data = resource
            .get("associated_data")
            .and_then(Value::as_str)
            .unwrap_or("");

        let key_bytes = self.config.api_v3_key.as_bytes();
        if key_bytes.len() != 32 {
            return Err(PaymentChannelError::Config(format!(
                "WECHAT_APIV3_KEY must be exactly 32 bytes, got {}",
                key_bytes.len()
            )));
        }
        let cipher = Aes256Gcm::new_from_slice(key_bytes)
            .map_err(|e| PaymentChannelError::Config(format!("invalid APIv3 key: {e}")))?;
        let ciphertext = STANDARD.decode(ciphertext_b64.trim()).map_err(|e| {
            PaymentChannelError::InvalidCallback(format!("invalid ciphertext: {e}"))
        })?;
        if resource_nonce.len() != 12 {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "invalid resource nonce length: {}",
                resource_nonce.len()
            )));
        }
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(resource_nonce.as_bytes()),
                Payload {
                    msg: &ciphertext,
                    aad: associated_data.as_bytes(),
                },
            )
            .map_err(|_| {
                PaymentChannelError::InvalidCallback(
                    "failed to decrypt callback resource".to_string(),
                )
            })?;
        let transaction: Value = serde_json::from_slice(&plaintext).map_err(|e| {
            PaymentChannelError::InvalidCallback(format!("invalid decrypted resource JSON: {e}"))
        })?;

        let mch_id = transaction
            .get("mchid")
            .and_then(Value::as_str)
            .unwrap_or("");
        if mch_id != self.config.mch_id {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "mchid mismatch: {mch_id}"
            )));
        }
        let app_id = transaction
            .get("appid")
            .and_then(Value::as_str)
            .unwrap_or("");
        if app_id != self.config.app_id {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "appid mismatch: {app_id}"
            )));
        }
        let order_no = transaction
            .get("out_trade_no")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PaymentChannelError::InvalidCallback("missing out_trade_no".to_string())
            })?
            .to_string();
        let channel_txn_id = transaction
            .get("transaction_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                PaymentChannelError::InvalidCallback("missing transaction_id".to_string())
            })?
            .to_string();
        let amount_minor = transaction
            .get("amount")
            .and_then(|a| a.get("total"))
            .and_then(Value::as_i64)
            .ok_or_else(|| {
                PaymentChannelError::InvalidCallback("missing amount.total".to_string())
            })?;
        let amount_currency = transaction
            .get("amount")
            .and_then(|a| a.get("currency"))
            .and_then(Value::as_str)
            .unwrap_or(self.config.currency.code());
        let currency = Currency::from_code(amount_currency).ok_or_else(|| {
            PaymentChannelError::InvalidCallback(format!("unsupported currency: {amount_currency}"))
        })?;
        if currency != self.config.currency {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "currency mismatch: expected {}, got {}",
                self.config.currency, currency
            )));
        }
        let trade_state = transaction
            .get("trade_state")
            .and_then(Value::as_str)
            .unwrap_or("");
        let paid = trade_state == "SUCCESS";
        let event_id = envelope
            .get("id")
            .and_then(Value::as_str)
            .filter(|v| !v.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("wechat:{channel_txn_id}:{trade_state}"));

        Ok(VerifiedPaymentEvent {
            provider_event_id: event_id,
            order_no,
            channel_txn_id,
            amount_minor,
            currency,
            paid,
            raw: transaction,
        })
    }
}

fn random_nonce() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Convert a WeChat Pay timestamp (seconds or RFC3339) into a UTC datetime.
/// Exposed for tests that need to validate callback freshness.
pub fn parse_wechat_timestamp(value: &str) -> Option<chrono::DateTime<Utc>> {
    if let Ok(secs) = value.trim().parse::<i64>() {
        return Utc.timestamp_opt(secs, 0).single();
    }
    chrono::DateTime::parse_from_rfc3339(value.trim())
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}
