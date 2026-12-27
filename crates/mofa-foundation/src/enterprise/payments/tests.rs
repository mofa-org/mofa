//! Cryptographic and protocol tests for the Alipay and WeChat Pay channels.
//! Keys are generated in-memory per test and never persisted.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use aes_gcm::aead::{Aead, Payload};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{Duration as ChronoDuration, Utc};
use mofa_kernel::enterprise::{
    CreatePaymentRequest, Currency, PaymentChannel, PaymentChannelKind, RefundRequest,
};
use rsa::pkcs8::{EncodePrivateKey, EncodePublicKey, LineEnding};
use rsa::{RsaPrivateKey, RsaPublicKey};
use serde_json::json;

use super::alipay::{AlipayChannel, AlipayConfig, sign_content};
use super::wechat::{WechatPayChannel, WechatPayConfig, parse_wechat_timestamp};
use super::{
    minor_to_fiat, parse_fiat_to_minor, parse_form_body, rsa_sign_sha256_b64, rsa_verify_sha256_b64,
};

fn key_pair() -> (String, String) {
    let mut rng = rand::thread_rng();
    let private = RsaPrivateKey::new(&mut rng, 1024).expect("generate test RSA key");
    let public = RsaPublicKey::from(&private);
    let private_pem = private
        .to_pkcs8_pem(LineEnding::LF)
        .expect("encode private key")
        .to_string();
    let public_pem = public
        .to_public_key_pem(LineEnding::LF)
        .expect("encode public key");
    (private_pem, public_pem)
}

fn encode_form(params: &BTreeMap<String, String>) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn read_http_request(stream: &mut std::net::TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = stream.read(&mut chunk).expect("read request");
        if n == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..n]);
        let text = String::from_utf8_lossy(&buffer);
        if let Some(pos) = text.find("\r\n\r\n") {
            let header_end = pos + 4;
            let headers = &text[..pos];
            let content_length = headers
                .lines()
                .find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            if buffer.len() >= header_end + content_length {
                break;
            }
        }
    }
    String::from_utf8(buffer).expect("request is UTF-8")
}

fn split_request(raw: &str) -> (String, String) {
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((raw, ""));
    (head.to_string(), body.to_string())
}

#[test]
fn alipay_sign_content_sorts_and_excludes_signature_fields() {
    let mut params = BTreeMap::new();
    params.insert("app_id".to_string(), "2021000000000001".to_string());
    params.insert("method".to_string(), "alipay.trade.precreate".to_string());
    params.insert(
        "biz_content".to_string(),
        "{\"out_trade_no\":\"RCH-1\"}".to_string(),
    );
    params.insert("sign".to_string(), "ignored".to_string());
    params.insert("sign_type".to_string(), "RSA2".to_string());
    let content = sign_content(&params);
    assert_eq!(
        content,
        "app_id=2021000000000001&biz_content={\"out_trade_no\":\"RCH-1\"}&method=alipay.trade.precreate"
    );
    assert!(!content.contains("sign="));
}

#[test]
fn fiat_parsing_and_formatting_are_exact() {
    assert_eq!(parse_fiat_to_minor("12.34").unwrap(), 1234);
    assert_eq!(parse_fiat_to_minor("12.3").unwrap(), 1230);
    assert_eq!(parse_fiat_to_minor("12").unwrap(), 1200);
    assert_eq!(parse_fiat_to_minor("0.01").unwrap(), 1);
    assert_eq!(parse_fiat_to_minor(" 99.90 ").unwrap(), 9990);
    for bad in ["", "-1.00", "+1.00", "1.234", "1.2.3", "abc", "1e3", ".5"] {
        assert!(parse_fiat_to_minor(bad).is_err(), "should reject {bad:?}");
    }
    assert_eq!(minor_to_fiat(1234), "12.34");
    assert_eq!(minor_to_fiat(5), "0.05");
    assert_eq!(minor_to_fiat(100), "1.00");
}

#[test]
fn form_body_parsing_decodes_values() {
    let params = parse_form_body("b=2&a=hello%20world&sign_type=RSA2&empty=");
    assert_eq!(params.get("a").map(String::as_str), Some("hello world"));
    assert_eq!(params.get("b").map(String::as_str), Some("2"));
    assert_eq!(params.get("sign_type").map(String::as_str), Some("RSA2"));
    assert_eq!(params.get("empty").map(String::as_str), Some(""));
}

#[test]
fn rsa_sign_and_verify_roundtrip() {
    let (private_pem, public_pem) = key_pair();
    let signature = rsa_sign_sha256_b64(&private_pem, b"hello mofa").unwrap();
    rsa_verify_sha256_b64(&public_pem, b"hello mofa", &signature).unwrap();
    assert!(rsa_verify_sha256_b64(&public_pem, b"hello mofa!", &signature).is_err());
    let (other_private, other_public) = key_pair();
    let other_sig = rsa_sign_sha256_b64(&other_private, b"hello mofa").unwrap();
    assert!(rsa_verify_sha256_b64(&public_pem, b"hello mofa", &other_sig).is_err());
    assert!(rsa_verify_sha256_b64(&other_public, b"hello mofa", "not-base64").is_err());
}

#[test]
fn alipay_callback_verification() {
    // Merchant application key (channel config) and Alipay platform key.
    let (merchant_private_pem, _merchant_public_pem) = key_pair();
    let (alipay_private_pem, alipay_public_pem) = key_pair();
    let config = AlipayConfig::new(
        "2021000000000001",
        merchant_private_pem,
        alipay_public_pem,
        "https://merchant.example/api/v1/payments/webhooks/alipay",
    );
    let channel = AlipayChannel::new(config);

    let mut params = BTreeMap::new();
    params.insert("app_id".to_string(), "2021000000000001".to_string());
    params.insert("notify_id".to_string(), "notify-123".to_string());
    params.insert("out_trade_no".to_string(), "RCH-1001".to_string());
    params.insert("trade_no".to_string(), "2026122022001400001".to_string());
    params.insert("trade_status".to_string(), "TRADE_SUCCESS".to_string());
    params.insert("total_amount".to_string(), "12.34".to_string());
    params.insert("charset".to_string(), "utf-8".to_string());
    let content = sign_content(&params);
    let signature = rsa_sign_sha256_b64(&alipay_private_pem, content.as_bytes()).unwrap();
    params.insert("sign_type".to_string(), "RSA2".to_string());
    params.insert("sign".to_string(), signature);

    let body = encode_form(&params);
    let event = channel
        .verify_callback(&HashMap::new(), body.as_bytes())
        .expect("valid callback");
    assert!(event.paid);
    assert_eq!(event.provider_event_id, "notify-123");
    assert_eq!(event.order_no, "RCH-1001");
    assert_eq!(event.channel_txn_id, "2026122022001400001");
    assert_eq!(event.amount_minor, 1234);
    assert_eq!(event.currency, Currency::Cny);

    // Tampered amount must fail signature verification.
    let tampered = body.replace("total_amount=12.34", "total_amount=12.35");
    assert!(
        channel
            .verify_callback(&HashMap::new(), tampered.as_bytes())
            .is_err()
    );

    // Wrong app_id must fail even with a valid signature.
    let mut wrong_params = params.clone();
    wrong_params.insert("app_id".to_string(), "2021999999999999".to_string());
    wrong_params.remove("sign");
    let wrong_content = sign_content(&wrong_params);
    let wrong_sig = rsa_sign_sha256_b64(&alipay_private_pem, wrong_content.as_bytes()).unwrap();
    wrong_params.insert("sign".to_string(), wrong_sig);
    let wrong_body = encode_form(&wrong_params);
    assert!(
        channel
            .verify_callback(&HashMap::new(), wrong_body.as_bytes())
            .is_err()
    );

    // Non-success trade status is verified but not marked paid.
    let mut pending_params = params.clone();
    pending_params.insert("trade_status".to_string(), "WAIT_BUYER_PAY".to_string());
    pending_params.remove("sign");
    let pending_content = sign_content(&pending_params);
    let pending_sig = rsa_sign_sha256_b64(&alipay_private_pem, pending_content.as_bytes()).unwrap();
    pending_params.insert("sign".to_string(), pending_sig);
    let pending_body = encode_form(&pending_params);
    let pending_event = channel
        .verify_callback(&HashMap::new(), pending_body.as_bytes())
        .expect("valid pending callback");
    assert!(!pending_event.paid);
}

#[tokio::test]
async fn alipay_create_payment_signs_request() {
    let (merchant_private_pem, merchant_public_pem) = key_pair();
    let (_alipay_private_pem, alipay_public_pem) = key_pair();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");
        let raw = read_http_request(&mut stream);
        let response_body = r#"{"alipay_trade_precreate_response":{"code":"10000","msg":"Success","out_trade_no":"RCH-ALI-1","qr_code":"https://qr.alipay.com/bax-test"}}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        raw
    });

    let config = AlipayConfig::new(
        "2021000000000001",
        merchant_private_pem,
        alipay_public_pem,
        "https://merchant.example/notify",
    )
    .with_gateway_url(format!("http://{addr}/gateway.do"));
    let channel = AlipayChannel::new(config);
    let request = CreatePaymentRequest {
        order_no: "RCH-ALI-1".to_string(),
        subject: "MoFA credits".to_string(),
        amount_minor: 1234,
        currency: Currency::Cny,
        notify_url: "https://merchant.example/notify".to_string(),
        expires_at: Utc::now() + ChronoDuration::minutes(15),
    };
    let intent = channel
        .create_payment(&request)
        .await
        .expect("create payment");
    assert_eq!(
        intent.qr_code.as_deref(),
        Some("https://qr.alipay.com/bax-test")
    );

    let raw = server.join().expect("mock server thread");
    let (head, body) = split_request(&raw);
    assert!(head.starts_with("POST /gateway.do HTTP/1.1"));
    let params = parse_form_body(&body);
    assert_eq!(
        params.get("method").map(String::as_str),
        Some("alipay.trade.precreate")
    );
    assert_eq!(params.get("sign_type").map(String::as_str), Some("RSA2"));
    let sign = params.get("sign").expect("signature present");
    let content = sign_content(&params);
    rsa_verify_sha256_b64(&merchant_public_pem, content.as_bytes(), sign)
        .expect("merchant request signature verifies");
    let biz: serde_json::Value =
        serde_json::from_str(params.get("biz_content").expect("biz_content")).expect("biz JSON");
    assert_eq!(biz["out_trade_no"], "RCH-ALI-1");
    assert_eq!(biz["total_amount"], "12.34");
    assert_eq!(biz["product_code"], "FACE_TO_FACE_PAYMENT");
}

#[test]
fn wechat_callback_verification_and_decryption() {
    let (merchant_private_pem, _merchant_public_pem) = key_pair();
    let (platform_private_pem, platform_public_pem) = key_pair();
    let api_v3_key = b"0123456789abcdef0123456789abcdef";
    let config = WechatPayConfig::new(
        "1900000001",
        "wx0000000001",
        "SERIAL0001",
        merchant_private_pem,
        platform_public_pem,
        std::str::from_utf8(api_v3_key).unwrap(),
        "https://merchant.example/api/v1/payments/webhooks/wechat",
    );
    let channel = WechatPayChannel::new(config);

    let transaction = json!({
        "mchid": "1900000001",
        "appid": "wx0000000001",
        "out_trade_no": "RCH-WX-1",
        "transaction_id": "420000000120261220",
        "trade_state": "SUCCESS",
        "amount": { "total": 1234, "currency": "CNY" },
        "payer": { "openid": "o-test" }
    });
    let nonce = "abcdefghijkl";
    let aad = "transaction";
    let cipher = Aes256Gcm::new_from_slice(api_v3_key).unwrap();
    let ciphertext = cipher
        .encrypt(
            Nonce::from_slice(nonce.as_bytes()),
            Payload {
                msg: transaction.to_string().as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .unwrap();
    let envelope = json!({
        "id": "evt-001",
        "create_time": "2026-12-20T10:00:00+08:00",
        "resource_type": "encrypt-resource",
        "event_type": "TRANSACTION.SUCCESS",
        "resource": {
            "algorithm": "AEAD_AES_256_GCM",
            "ciphertext": STANDARD.encode(ciphertext),
            "associated_data": aad,
            "nonce": nonce,
            "original_type": "transaction"
        }
    });
    let body = envelope.to_string();
    let timestamp = Utc::now().timestamp().to_string();
    let header_nonce = "headernonce123";
    let sign_message = format!("{timestamp}\n{header_nonce}\n{body}\n");
    let signature = rsa_sign_sha256_b64(&platform_private_pem, sign_message.as_bytes()).unwrap();
    let headers = HashMap::from([
        ("Wechatpay-Timestamp".to_string(), timestamp.clone()),
        ("Wechatpay-Nonce".to_string(), header_nonce.to_string()),
        ("Wechatpay-Signature".to_string(), signature.clone()),
        (
            "Wechatpay-Serial".to_string(),
            "PLATFORM-SERIAL".to_string(),
        ),
    ]);

    let event = channel
        .verify_callback(&headers, body.as_bytes())
        .expect("valid callback");
    assert!(event.paid);
    assert_eq!(event.provider_event_id, "evt-001");
    assert_eq!(event.order_no, "RCH-WX-1");
    assert_eq!(event.channel_txn_id, "420000000120261220");
    assert_eq!(event.amount_minor, 1234);
    assert_eq!(event.currency, Currency::Cny);
    assert_eq!(event.raw["trade_state"], "SUCCESS");

    // Tampered signature must be rejected.
    let mut bad_headers = headers.clone();
    bad_headers.insert(
        "Wechatpay-Signature".to_string(),
        format!("{}AAAA", &signature[..signature.len() - 4]),
    );
    assert!(
        channel
            .verify_callback(&bad_headers, body.as_bytes())
            .is_err()
    );

    // Tampered body must be rejected before decryption.
    let tampered_body = body.replace("evt-001", "evt-002");
    assert!(
        channel
            .verify_callback(&headers, tampered_body.as_bytes())
            .is_err()
    );

    // Valid signature but mismatched mchid must be rejected.
    let wrong_tx = json!({
        "mchid": "1900009999",
        "appid": "wx0000000001",
        "out_trade_no": "RCH-WX-2",
        "transaction_id": "420000000120261221",
        "trade_state": "SUCCESS",
        "amount": { "total": 1234, "currency": "CNY" }
    });
    let wrong_cipher = cipher
        .encrypt(
            Nonce::from_slice(nonce.as_bytes()),
            Payload {
                msg: wrong_tx.to_string().as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .unwrap();
    let wrong_envelope = json!({
        "id": "evt-003",
        "resource": {
            "algorithm": "AEAD_AES_256_GCM",
            "ciphertext": STANDARD.encode(wrong_cipher),
            "associated_data": aad,
            "nonce": nonce
        }
    });
    let wrong_body = wrong_envelope.to_string();
    let wrong_sig = rsa_sign_sha256_b64(
        &platform_private_pem,
        format!("{timestamp}\n{header_nonce}\n{wrong_body}\n").as_bytes(),
    )
    .unwrap();
    let mut wrong_headers = headers.clone();
    wrong_headers.insert("Wechatpay-Signature".to_string(), wrong_sig);
    assert!(
        channel
            .verify_callback(&wrong_headers, wrong_body.as_bytes())
            .is_err()
    );
}

#[tokio::test]
async fn wechat_create_payment_signs_request_and_parses_response() {
    let (merchant_private_pem, merchant_public_pem) = key_pair();
    let (_platform_private_pem, platform_public_pem) = key_pair();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");

    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept connection");
        let raw = read_http_request(&mut stream);
        let response_body = r#"{"code_url":"weixin://wxpay/bizpayurl?pr=test123"}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        raw
    });

    let config = WechatPayConfig::new(
        "1900000001",
        "wx0000000001",
        "SERIAL0001",
        merchant_private_pem,
        platform_public_pem,
        "0123456789abcdef0123456789abcdef",
        "https://merchant.example/api/v1/payments/webhooks/wechat",
    )
    .with_api_base(format!("http://{addr}"));
    let channel = WechatPayChannel::new(config);
    let request = CreatePaymentRequest {
        order_no: "RCH-WX-2".to_string(),
        subject: "MoFA credits".to_string(),
        amount_minor: 2500,
        currency: Currency::Cny,
        notify_url: "https://merchant.example/api/v1/payments/webhooks/wechat".to_string(),
        expires_at: Utc::now() + ChronoDuration::minutes(15),
    };
    let intent = channel
        .create_payment(&request)
        .await
        .expect("create payment");
    assert_eq!(
        intent.qr_code.as_deref(),
        Some("weixin://wxpay/bizpayurl?pr=test123")
    );

    let raw = server.join().expect("mock server thread");
    let (head, body) = split_request(&raw);
    let first_line = head.lines().next().unwrap_or("");
    assert_eq!(first_line, "POST /v3/pay/transactions/native HTTP/1.1");
    let auth_line = head
        .lines()
        .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
        .expect("Authorization header");
    let auth = auth_line
        .split_once(':')
        .map(|(_, v)| v.trim())
        .unwrap_or("");
    assert!(auth.starts_with("WECHATPAY2-SHA256-RSA2048 "));
    let fields: HashMap<String, String> = auth
        .trim_start_matches("WECHATPAY2-SHA256-RSA2048 ")
        .split(',')
        .filter_map(|part| part.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().trim_matches('"').to_string()))
        .collect();
    assert_eq!(fields.get("mchid").map(String::as_str), Some("1900000001"));
    assert_eq!(
        fields.get("serial_no").map(String::as_str),
        Some("SERIAL0001")
    );
    let timestamp = fields.get("timestamp").expect("timestamp");
    let nonce = fields.get("nonce_str").expect("nonce_str");
    let signature = fields.get("signature").expect("signature");
    let message = format!("POST\n/v3/pay/transactions/native\n{timestamp}\n{nonce}\n{body}\n");
    rsa_verify_sha256_b64(&merchant_public_pem, message.as_bytes(), signature)
        .expect("wechat request signature verifies");

    let parsed: serde_json::Value = serde_json::from_str(&body).expect("request JSON");
    assert_eq!(parsed["appid"], "wx0000000001");
    assert_eq!(parsed["mchid"], "1900000001");
    assert_eq!(parsed["out_trade_no"], "RCH-WX-2");
    assert_eq!(parsed["amount"]["total"], 2500);
    assert_eq!(parsed["amount"]["currency"], "CNY");
}

#[tokio::test]
async fn wechat_query_and_refund_map_statuses() {
    let (merchant_private_pem, _merchant_public_pem) = key_pair();
    let (_platform_private_pem, platform_public_pem) = key_pair();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("local addr");
    let server = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept connection");
            let raw = read_http_request(&mut stream);
            let response_body = if index == 0 {
                r#"{"appid":"wx0000000001","mchid":"1900000001","out_trade_no":"RCH-WX-3","transaction_id":"4200000003","trade_state":"SUCCESS","amount":{"total":500,"currency":"CNY"}}"#
            } else {
                r#"{"refund_id":"5030000001","out_refund_no":"REF-1","status":"PROCESSING"}"#
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                response_body.len(),
                response_body
            );
            stream
                .write_all(response.as_bytes())
                .expect("write response");
            requests.push(raw);
        }
        requests
    });
    let config = WechatPayConfig::new(
        "1900000001",
        "wx0000000001",
        "SERIAL0001",
        merchant_private_pem,
        platform_public_pem,
        "0123456789abcdef0123456789abcdef",
        "https://merchant.example/notify",
    )
    .with_api_base(format!("http://{addr}"));
    let channel = WechatPayChannel::new(config);

    let query = channel.query_payment("RCH-WX-3").await.expect("query");
    assert_eq!(
        query.status,
        mofa_kernel::enterprise::ChannelPaymentStatus::Paid
    );
    assert_eq!(query.channel_txn_id.as_deref(), Some("4200000003"));
    assert_eq!(query.amount_minor, Some(500));
    assert_eq!(query.currency, Some(Currency::Cny));

    let refund = channel
        .refund(&RefundRequest {
            order_no: "RCH-WX-3".to_string(),
            refund_no: "REF-1".to_string(),
            amount_minor: 500,
            total_amount_minor: 500,
            reason: Some("requested by customer".to_string()),
        })
        .await
        .expect("refund");
    assert_eq!(
        refund.status,
        mofa_kernel::enterprise::RefundStatus::Pending
    );
    assert_eq!(refund.channel_refund_id.as_deref(), Some("5030000001"));

    let requests = server.join().expect("mock server thread");
    let (query_head, _) = split_request(&requests[0]);
    assert!(
        query_head.starts_with("GET /v3/pay/transactions/out-trade-no/RCH-WX-3?mchid=1900000001")
    );
    let (refund_head, refund_body) = split_request(&requests[1]);
    assert!(refund_head.starts_with("POST /v3/refund/domestic/refunds"));
    let parsed: serde_json::Value = serde_json::from_str(&refund_body).expect("refund JSON");
    assert_eq!(parsed["out_refund_no"], "REF-1");
    assert_eq!(parsed["amount"]["refund"], 500);
    assert_eq!(parsed["amount"]["total"], 500);
}

#[test]
fn wechat_timestamp_parsing() {
    assert_eq!(
        parse_wechat_timestamp("1766215200").map(|dt| dt.timestamp()),
        Some(1766215200)
    );
    assert!(parse_wechat_timestamp("2026-12-20T10:00:00+08:00").is_some());
    assert!(parse_wechat_timestamp("not-a-time").is_none());
}

#[test]
fn wechat_kind_is_reported() {
    let (merchant_private_pem, _) = key_pair();
    let (_, platform_public_pem) = key_pair();
    let config = WechatPayConfig::new(
        "1900000001",
        "wx0000000001",
        "SERIAL0001",
        merchant_private_pem,
        platform_public_pem,
        "0123456789abcdef0123456789abcdef",
        "https://merchant.example/notify",
    );
    assert_eq!(
        WechatPayChannel::new(config).kind(),
        PaymentChannelKind::Wechat
    );
    let (merchant_private_pem, _) = key_pair();
    let (_, alipay_public_pem) = key_pair();
    let alipay = AlipayChannel::new(AlipayConfig::new(
        "app",
        merchant_private_pem,
        alipay_public_pem,
        "https://merchant.example/notify",
    ));
    assert_eq!(alipay.kind(), PaymentChannelKind::Alipay);
}
