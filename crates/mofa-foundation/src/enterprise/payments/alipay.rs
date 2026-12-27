//! Alipay face-to-face (precreate) payment channel using RSA2 signatures.

use std::collections::{BTreeMap, HashMap};

use async_trait::async_trait;
use chrono::{Duration, Utc};
use mofa_kernel::enterprise::{
    ChannelPaymentStatus, CreatePaymentRequest, Currency, EnterpriseError, PaymentChannel,
    PaymentChannelError, PaymentChannelKind, PaymentIntent, PaymentQueryResult, RefundRequest,
    RefundResult, RefundStatus, VerifiedPaymentEvent,
};
use serde_json::{Value, json};

use super::{
    env_secret, minor_to_fiat, parse_fiat_to_minor, parse_form_body, rsa_sign_sha256_b64,
    rsa_verify_sha256_b64,
};

/// Configuration for the Alipay channel. Private/public keys are loaded from
/// the environment or files and never stored in the database.
#[derive(Debug, Clone)]
pub struct AlipayConfig {
    /// Alipay application ID.
    pub app_id: String,
    /// Merchant application private key (RSA2, PEM).
    pub private_key_pem: String,
    /// Alipay public key used to verify callbacks (PEM).
    pub alipay_public_key_pem: String,
    /// OpenAPI gateway URL.
    pub gateway_url: String,
    /// Asynchronous notification URL registered with Alipay.
    pub notify_url: String,
    /// Currency used for orders on this channel.
    pub currency: Currency,
}

impl AlipayConfig {
    /// Create a config with the production gateway and CNY currency.
    pub fn new(
        app_id: impl Into<String>,
        private_key_pem: impl Into<String>,
        alipay_public_key_pem: impl Into<String>,
        notify_url: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            private_key_pem: private_key_pem.into(),
            alipay_public_key_pem: alipay_public_key_pem.into(),
            gateway_url: "https://openapi.alipay.com/gateway.do".to_string(),
            notify_url: notify_url.into(),
            currency: Currency::Cny,
        }
    }

    /// Override the gateway URL (e.g. sandbox or a mock server).
    pub fn with_gateway_url(mut self, url: impl Into<String>) -> Self {
        self.gateway_url = url.into();
        self
    }

    /// Override the currency (defaults to CNY).
    pub fn with_currency(mut self, currency: Currency) -> Self {
        self.currency = currency;
        self
    }

    /// Load configuration from environment variables:
    /// `ALIPAY_APP_ID`, `ALIPAY_PRIVATE_KEY`/`ALIPAY_PRIVATE_KEY_PATH`,
    /// `ALIPAY_PUBLIC_KEY`/`ALIPAY_PUBLIC_KEY_PATH`, `ALIPAY_NOTIFY_URL`,
    /// `ALIPAY_GATEWAY_URL`, `ALIPAY_CURRENCY`.
    ///
    /// Returns `Ok(None)` when `ALIPAY_APP_ID` is not configured.
    pub fn from_env() -> Result<Option<Self>, EnterpriseError> {
        let app_id = match std::env::var("ALIPAY_APP_ID") {
            Ok(v) if !v.trim().is_empty() => v,
            _ => return Ok(None),
        };
        let private_key_pem = env_secret("ALIPAY_PRIVATE_KEY", "ALIPAY_PRIVATE_KEY_PATH")
            .ok_or_else(|| {
                EnterpriseError::InvalidInput(
                    "ALIPAY_PRIVATE_KEY or ALIPAY_PRIVATE_KEY_PATH must be set".to_string(),
                )
            })?;
        let alipay_public_key_pem = env_secret("ALIPAY_PUBLIC_KEY", "ALIPAY_PUBLIC_KEY_PATH")
            .ok_or_else(|| {
                EnterpriseError::InvalidInput(
                    "ALIPAY_PUBLIC_KEY or ALIPAY_PUBLIC_KEY_PATH must be set".to_string(),
                )
            })?;
        let notify_url = std::env::var("ALIPAY_NOTIFY_URL").unwrap_or_default();
        let mut config = Self::new(app_id, private_key_pem, alipay_public_key_pem, notify_url);
        if let Ok(url) = std::env::var("ALIPAY_GATEWAY_URL")
            && !url.trim().is_empty()
        {
            config.gateway_url = url;
        }
        if let Ok(currency) = std::env::var("ALIPAY_CURRENCY")
            && !currency.trim().is_empty()
        {
            config.currency = Currency::parse(&currency)
                .map_err(|e| EnterpriseError::InvalidInput(e.to_string()))?;
        }
        Ok(Some(config))
    }
}

/// Alipay payment channel implementation.
#[derive(Clone)]
pub struct AlipayChannel {
    config: AlipayConfig,
    client: reqwest::Client,
}

impl AlipayChannel {
    /// Create a channel from configuration.
    pub fn new(config: AlipayConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, client }
    }

    /// Create a channel with a custom HTTP client (useful for tests).
    pub fn with_client(config: AlipayConfig, client: reqwest::Client) -> Self {
        Self { config, client }
    }

    /// Borrow the configuration.
    pub fn config(&self) -> &AlipayConfig {
        &self.config
    }

    fn sign_params(
        &self,
        params: &BTreeMap<String, String>,
    ) -> Result<String, PaymentChannelError> {
        let content = sign_content(params);
        rsa_sign_sha256_b64(&self.config.private_key_pem, content.as_bytes())
    }

    async fn execute(
        &self,
        method: &str,
        biz_content: Value,
        extra: &[(&str, String)],
    ) -> Result<Value, PaymentChannelError> {
        let now = Utc::now() + Duration::hours(8);
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        params.insert("app_id".to_string(), self.config.app_id.clone());
        params.insert("method".to_string(), method.to_string());
        params.insert("format".to_string(), "JSON".to_string());
        params.insert("charset".to_string(), "utf-8".to_string());
        params.insert("sign_type".to_string(), "RSA2".to_string());
        params.insert(
            "timestamp".to_string(),
            now.format("%Y-%m-%d %H:%M:%S").to_string(),
        );
        params.insert("version".to_string(), "1.0".to_string());
        params.insert("biz_content".to_string(), biz_content.to_string());
        for (key, value) in extra {
            if !value.is_empty() {
                params.insert((*key).to_string(), value.clone());
            }
        }
        let sign = self.sign_params(&params)?;
        params.insert("sign".to_string(), sign);

        let response = self
            .client
            .post(&self.config.gateway_url)
            .form(&params)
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
                "alipay gateway returned HTTP {status}: {text}"
            )));
        }
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| PaymentChannelError::Channel(format!("invalid JSON response: {e}")))?;
        let response_key = format!("{}_response", method.replace('.', "_"));
        let node = json.get(&response_key).cloned().ok_or_else(|| {
            PaymentChannelError::Channel(format!("missing `{response_key}` in Alipay response"))
        })?;
        let code = node.get("code").and_then(Value::as_str).unwrap_or("");
        if code != "10000" {
            let msg = node
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let sub_msg = node.get("sub_msg").and_then(Value::as_str).unwrap_or("");
            let sub_code = node.get("sub_code").and_then(Value::as_str).unwrap_or("");
            return Err(PaymentChannelError::Channel(format!(
                "alipay {method} failed: code={code} msg={msg} sub_code={sub_code} sub_msg={sub_msg}"
            )));
        }
        Ok(node)
    }
}

/// Build the canonical Alipay RSA2 signing content: sorted `k=v` pairs joined
/// by `&`, excluding `sign` and `sign_type`.
pub(crate) fn sign_content(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .filter(|(k, _)| k.as_str() != "sign" && k.as_str() != "sign_type")
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

#[async_trait]
impl PaymentChannel for AlipayChannel {
    fn kind(&self) -> PaymentChannelKind {
        PaymentChannelKind::Alipay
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
        let biz = json!({
            "out_trade_no": request.order_no,
            "total_amount": minor_to_fiat(request.amount_minor),
            "subject": request.subject,
            "product_code": "FACE_TO_FACE_PAYMENT",
            "timeout_express": "15m",
        });
        let node = self
            .execute("alipay.trade.precreate", biz, &[("notify_url", notify_url)])
            .await?;
        let qr_code = node
            .get("qr_code")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or_else(|| {
                PaymentChannelError::Channel(
                    "alipay precreate response missing qr_code".to_string(),
                )
            })?;
        Ok(PaymentIntent {
            qr_code: Some(qr_code),
            pay_url: None,
            channel_txn_id: None,
            raw: Some(node),
        })
    }

    async fn query_payment(
        &self,
        order_no: &str,
    ) -> Result<PaymentQueryResult, PaymentChannelError> {
        let node = self
            .execute(
                "alipay.trade.query",
                json!({ "out_trade_no": order_no }),
                &[],
            )
            .await?;
        let status = match node
            .get("trade_status")
            .and_then(Value::as_str)
            .unwrap_or("")
        {
            "TRADE_SUCCESS" | "TRADE_FINISHED" => ChannelPaymentStatus::Paid,
            "WAIT_BUYER_PAY" => ChannelPaymentStatus::Pending,
            "TRADE_CLOSED" => ChannelPaymentStatus::Closed,
            _ => ChannelPaymentStatus::Unknown,
        };
        let amount_minor = match node.get("total_amount").and_then(Value::as_str) {
            Some(raw) => Some(parse_fiat_to_minor(raw)?),
            None => None,
        };
        Ok(PaymentQueryResult {
            status,
            channel_txn_id: node
                .get("trade_no")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            amount_minor,
            currency: Some(self.config.currency),
            raw: Some(node),
        })
    }

    async fn refund(&self, request: &RefundRequest) -> Result<RefundResult, PaymentChannelError> {
        let mut biz = json!({
            "out_trade_no": request.order_no,
            "out_request_no": request.refund_no,
            "refund_amount": minor_to_fiat(request.amount_minor),
        });
        if let Some(reason) = &request.reason
            && !reason.trim().is_empty()
        {
            biz["refund_reason"] = Value::String(reason.clone());
        }
        let node = self.execute("alipay.trade.refund", biz, &[]).await?;
        let channel_refund_id = node
            .get("trade_no")
            .and_then(Value::as_str)
            .map(ToString::to_string);
        Ok(RefundResult {
            channel_refund_id,
            status: RefundStatus::Success,
            raw: Some(node),
        })
    }

    async fn close_payment(&self, order_no: &str) -> Result<(), PaymentChannelError> {
        self.execute(
            "alipay.trade.close",
            json!({ "out_trade_no": order_no }),
            &[],
        )
        .await?;
        Ok(())
    }

    fn verify_callback(
        &self,
        _headers: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<VerifiedPaymentEvent, PaymentChannelError> {
        let body_str = std::str::from_utf8(body)
            .map_err(|e| PaymentChannelError::InvalidCallback(format!("body is not UTF-8: {e}")))?;
        let params = parse_form_body(body_str);
        let sign = params
            .get("sign")
            .ok_or_else(|| PaymentChannelError::Signature("missing sign parameter".to_string()))?;
        let sign_type = params
            .get("sign_type")
            .map(String::as_str)
            .unwrap_or("RSA2");
        if sign_type != "RSA2" {
            return Err(PaymentChannelError::Signature(format!(
                "unsupported sign_type: {sign_type}"
            )));
        }
        let content = sign_content(&params);
        rsa_verify_sha256_b64(&self.config.alipay_public_key_pem, content.as_bytes(), sign)?;

        let app_id = params.get("app_id").map(String::as_str).unwrap_or("");
        if app_id != self.config.app_id {
            return Err(PaymentChannelError::InvalidCallback(format!(
                "app_id mismatch: {app_id}"
            )));
        }
        let order_no = params.get("out_trade_no").cloned().ok_or_else(|| {
            PaymentChannelError::InvalidCallback("missing out_trade_no".to_string())
        })?;
        let trade_no = params
            .get("trade_no")
            .cloned()
            .ok_or_else(|| PaymentChannelError::InvalidCallback("missing trade_no".to_string()))?;
        let total_amount = params.get("total_amount").ok_or_else(|| {
            PaymentChannelError::InvalidCallback("missing total_amount".to_string())
        })?;
        let amount_minor = parse_fiat_to_minor(total_amount)?;
        let trade_status = params.get("trade_status").map(String::as_str).unwrap_or("");
        let paid = matches!(trade_status, "TRADE_SUCCESS" | "TRADE_FINISHED");
        let provider_event_id = params
            .get("notify_id")
            .filter(|v| !v.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("alipay:{trade_no}:{trade_status}"));

        Ok(VerifiedPaymentEvent {
            provider_event_id,
            order_no,
            channel_txn_id: trade_no,
            amount_minor,
            currency: self.config.currency,
            paid,
            raw: serde_json::to_value(&params).unwrap_or(Value::Null),
        })
    }
}
