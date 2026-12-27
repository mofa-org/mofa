//! End-to-end HTTP tests for the enterprise billing API.
//!
//! Requires `MOFA_TEST_DATABASE_URL` (PostgreSQL). Each test runs in a unique
//! schema which is dropped at the end; when the variable is unset the test is
//! skipped.

#![cfg(feature = "enterprise")]

use std::collections::HashMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use chrono::Utc;
use mofa_foundation::enterprise::{EnterpriseServices, PostgresEnterpriseStore};
use mofa_gateway::handlers::enterprise_router;
use mofa_gateway::middleware::RateLimiter;
use mofa_gateway::server::{GatewayServer, ServerConfig};
use mofa_gateway::state::AppState;
use mofa_kernel::enterprise::{
    ChannelPaymentStatus, CreatePaymentRequest, Currency, EnterpriseResult, PaymentChannel,
    PaymentChannelError, PaymentChannelKind, PaymentIntent, PaymentQueryResult, RefundRequest,
    RefundResult, RefundStatus, VerifiedPaymentEvent,
};
use mofa_runtime::agent::registry::AgentRegistry;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_KEY: &str = "test-bootstrap-admin-key";

struct MockChannel;

#[async_trait]
impl PaymentChannel for MockChannel {
    fn kind(&self) -> PaymentChannelKind {
        PaymentChannelKind::Alipay
    }

    async fn create_payment(
        &self,
        request: &CreatePaymentRequest,
    ) -> Result<PaymentIntent, PaymentChannelError> {
        Ok(PaymentIntent {
            qr_code: Some(format!("https://qr.example/{}", request.order_no)),
            pay_url: None,
            channel_txn_id: None,
            raw: None,
        })
    }

    async fn query_payment(
        &self,
        _order_no: &str,
    ) -> Result<PaymentQueryResult, PaymentChannelError> {
        Ok(PaymentQueryResult {
            status: ChannelPaymentStatus::Unknown,
            channel_txn_id: None,
            amount_minor: None,
            currency: None,
            raw: None,
        })
    }

    async fn refund(&self, request: &RefundRequest) -> Result<RefundResult, PaymentChannelError> {
        Ok(RefundResult {
            channel_refund_id: Some(format!("channel-{}", request.refund_no)),
            status: RefundStatus::Success,
            raw: None,
        })
    }

    async fn close_payment(&self, _order_no: &str) -> Result<(), PaymentChannelError> {
        Ok(())
    }

    fn verify_callback(
        &self,
        _headers: &HashMap<String, String>,
        body: &[u8],
    ) -> Result<VerifiedPaymentEvent, PaymentChannelError> {
        let value: Value = serde_json::from_slice(body)
            .map_err(|e| PaymentChannelError::InvalidCallback(e.to_string()))?;
        Ok(VerifiedPaymentEvent {
            provider_event_id: value["event_id"].as_str().unwrap_or("evt").to_string(),
            order_no: value["order_no"].as_str().unwrap_or("").to_string(),
            channel_txn_id: value["txn_id"].as_str().unwrap_or("txn").to_string(),
            amount_minor: value["amount_minor"].as_i64().unwrap_or(0),
            currency: Currency::Cny,
            paid: value["paid"].as_bool().unwrap_or(true),
            raw: value.clone(),
        })
    }
}

fn build_app(services: Arc<EnterpriseServices>) -> axum::Router {
    let state = Arc::new(
        AppState::new(
            Arc::new(AgentRegistry::new()),
            Arc::new(RateLimiter::new(1000, std::time::Duration::from_secs(60))),
        )
        .with_enterprise(services),
    );
    enterprise_router().with_state(state)
}

async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = match body {
        Some(body) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn enterprise_http_closed_loop() {
    let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
        return;
    };
    if url.trim().is_empty() {
        return;
    }
    let schema = format!("mofa_gw_test_{}", Uuid::now_v7().simple());
    let store = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect");
    let store = Arc::new(store);
    store.run_migrations().await.expect("migrations");
    let services = Arc::new(
        EnterpriseServices::new(store.clone() as Arc<dyn mofa_kernel::enterprise::EnterpriseStore>)
            .with_bootstrap_admin_key(ADMIN_KEY)
            .with_channel(Arc::new(MockChannel)),
    );
    let app = build_app(services.clone());

    // Unauthenticated admin request is rejected.
    let (status, _) = send(&app, Method::GET, "/api/v1/admin/tenants", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Create tenant as platform admin.
    let (status, tenant) = send(
        &app,
        Method::POST,
        "/api/v1/admin/tenants",
        Some(ADMIN_KEY),
        Some(json!({ "name": "Acme", "slug": format!("acme-{}", Uuid::now_v7().simple()), "billing_currency": "CNY" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{tenant}");
    let tenant_id = tenant["id"].as_str().unwrap().to_string();

    // Create a user and a user-scoped API key.
    let (status, user) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{tenant_id}/users"),
        Some(ADMIN_KEY),
        Some(json!({ "email": "alice@example.com", "display_name": "Alice" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{user}");
    let user_id = user["id"].as_str().unwrap().to_string();

    let (status, issued) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{tenant_id}/api-keys"),
        Some(ADMIN_KEY),
        Some(json!({ "user_id": user_id, "name": "Alice key", "scopes": ["chat"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let user_key = issued["plaintext_key"].as_str().unwrap().to_string();
    assert!(user_key.starts_with("mofa_"));

    // User key cannot call admin endpoints.
    let (status, _) = send(
        &app,
        Method::GET,
        "/api/v1/admin/tenants",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Platform pricing setup.
    let (status, _) = send(
        &app,
        Method::POST,
        "/api/v1/admin/pricing/credit-rates",
        Some(ADMIN_KEY),
        Some(json!({ "currency": "CNY", "microcredits_per_fiat_unit": 1000000 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, _) = send(
        &app,
        Method::POST,
        "/api/v1/admin/pricing/rules",
        Some(ADMIN_KEY),
        Some(json!({
            "provider": "openai",
            "model_pattern": "gpt-4o*",
            "currency": "CNY",
            "input_price_micros_per_1k": 5000000,
            "output_price_micros_per_1k": 15000000
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    // Grant credits to the user account.
    let (status, grant) = send(
        &app,
        Method::POST,
        "/api/v1/admin/credits/grant",
        Some(ADMIN_KEY),
        Some(json!({
            "tenant_id": tenant_id,
            "user_id": user_id,
            "amount_microcredits": 5_000_000,
            "idempotency_key": "grant-1"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{grant}");

    let (status, balance) = send(
        &app,
        Method::GET,
        "/api/v1/credits/balance",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{balance}");
    assert_eq!(balance["balance_microcredits"], 5_000_000);

    let (status, txs) = send(
        &app,
        Method::GET,
        "/api/v1/credits/transactions",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(txs.as_array().unwrap().len(), 1);

    // Recharge package + order.
    let (status, package) = send(
        &app,
        Method::POST,
        "/api/v1/admin/recharge/packages",
        Some(ADMIN_KEY),
        Some(json!({
            "name": "Starter",
            "currency": "CNY",
            "price_minor": 1000,
            "base_microcredits": 2_000_000,
            "bonus_microcredits": 500_000
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{package}");
    let package_id = package["id"].as_str().unwrap().to_string();

    let (status, checkout) = send(
        &app,
        Method::POST,
        "/api/v1/recharge/orders",
        Some(&user_key),
        Some(json!({
            "package_id": package_id,
            "channel": "alipay",
            "notify_url": "https://merchant.example/notify"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{checkout}");
    let order_no = checkout["order"]["order_no"].as_str().unwrap().to_string();
    let order_amount = checkout["order"]["amount_minor"].as_i64().unwrap();
    assert!(checkout["intent"]["qr_code"].is_string());

    // Payment webhook (no auth; mock channel verifies payload).
    let webhook_body = json!({
        "event_id": "evt-1",
        "order_no": order_no,
        "txn_id": "alipay-txn-1",
        "amount_minor": order_amount,
        "paid": true
    });
    let (status, outcome) = send(
        &app,
        Method::POST,
        "/api/v1/payments/webhooks/alipay",
        None,
        Some(webhook_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{outcome}");
    assert_eq!(outcome["outcome"], "processed");

    // Balance increased by base + bonus (2.5M).
    let (status, balance) = send(
        &app,
        Method::GET,
        "/api/v1/credits/balance",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(balance["balance_microcredits"], 7_500_000);

    // Replaying the same webhook must not credit twice.
    let (status, _) = send(
        &app,
        Method::POST,
        "/api/v1/payments/webhooks/alipay",
        None,
        Some(webhook_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (_, balance) = send(
        &app,
        Method::GET,
        "/api/v1/credits/balance",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(balance["balance_microcredits"], 7_500_000);

    // Refund reverses the credited amount.
    let (status, refund) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/recharge/orders/{order_no}/refund"),
        Some(ADMIN_KEY),
        Some(json!({ "reason": "customer request" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{refund}");
    assert_eq!(refund["status"], "success");
    let (_, balance) = send(
        &app,
        Method::GET,
        "/api/v1/credits/balance",
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(balance["balance_microcredits"], 5_000_000);

    // Plans, subscriptions and statements.
    let (status, plan) = send(
        &app,
        Method::POST,
        "/api/v1/admin/plans",
        Some(ADMIN_KEY),
        Some(json!({
            "code": "pro-monthly",
            "name": "Pro Monthly",
            "price_minor": 9900,
            "currency": "CNY",
            "period": "monthly",
            "included_microcredits": 10_000_000,
            "overage_allowed": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");

    let (status, sub) = send(
        &app,
        Method::POST,
        "/api/v1/subscriptions",
        Some(&user_key),
        Some(json!({ "plan_code": "pro-monthly" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{sub}");
    let sub_id = sub["id"].as_str().unwrap().to_string();

    let (status, sub) = send(
        &app,
        Method::GET,
        &format!("/api/v1/subscriptions/{sub_id}"),
        Some(&user_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(sub["status"], "active");

    let now = Utc::now();
    let (status, statement) = send(
        &app,
        Method::POST,
        "/api/v1/admin/statements",
        Some(ADMIN_KEY),
        Some(json!({
            "tenant_id": tenant_id,
            "user_id": user_id,
            "period_start": (now - chrono::Duration::hours(1)).to_rfc3339(),
            "period_end": (now + chrono::Duration::hours(1)).to_rfc3339()
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{statement}");
    let statement_id = statement["id"].as_str().unwrap().to_string();

    let (status, statement) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/statements/{statement_id}/issue"),
        Some(ADMIN_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(statement["status"], "issued");

    let (status, statement) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/statements/{statement_id}/pay"),
        Some(ADMIN_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(statement["status"], "paid");

    // Usage report endpoint.
    let (status, report) = send(
        &app,
        Method::GET,
        &format!("/api/v1/admin/reports/usage?tenant_id={tenant_id}&group_by=model"),
        Some(ADMIN_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["group_by"], "model");

    // Audit logs recorded.
    let (status, logs) = send(
        &app,
        Method::GET,
        &format!("/api/v1/admin/audit-logs?tenant_id={tenant_id}"),
        Some(ADMIN_KEY),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(!logs.as_array().unwrap().is_empty());

    // Tenant isolation: a second tenant's key cannot read the first tenant's balance.
    let (status, tenant_b) = send(
        &app,
        Method::POST,
        "/api/v1/admin/tenants",
        Some(ADMIN_KEY),
        Some(json!({ "name": "Beta", "slug": format!("beta-{}", Uuid::now_v7().simple()), "billing_currency": "CNY" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let tenant_b_id = tenant_b["id"].as_str().unwrap();
    let (status, issued_b) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{tenant_b_id}/api-keys"),
        Some(ADMIN_KEY),
        Some(json!({ "name": "Beta tenant key", "scopes": ["chat"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let key_b = issued_b["plaintext_key"].as_str().unwrap();
    let (status, _) = send(
        &app,
        Method::GET,
        &format!("/api/v1/credits/transactions?tenant_id={tenant_id}"),
        Some(key_b),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // OpenAI-compatible inference gateway: enterprise key authentication and
    // DB-backed pricing are enforced before the orchestrator is invoked.
    #[cfg(feature = "openai-compat")]
    {
        let openai_app = mofa_gateway::openai_compat::GatewayServer::new(
            mofa_gateway::openai_compat::GatewayConfig::default().with_rpm(1000),
        )
        .with_enterprise(services.clone())
        .build_router();
        let openai_request = |token: Option<&str>, model: &str| {
            let mut builder = Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(header::CONTENT_TYPE, "application/json");
            if let Some(token) = token {
                builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            let mut request = builder
                .body(Body::from(
                    json!({
                        "model": model,
                        "messages": [{ "role": "user", "content": "hello" }]
                    })
                    .to_string(),
                ))
                .unwrap();
            request.extensions_mut().insert(axum::extract::ConnectInfo(
                "127.0.0.1:4242".parse::<std::net::SocketAddr>().unwrap(),
            ));
            request
        };
        let response = openai_app
            .clone()
            .oneshot(openai_request(None, "gpt-4o"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = openai_app
            .clone()
            .oneshot(openai_request(Some("mofa_invalid_key"), "gpt-4o"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = openai_app
            .clone()
            .oneshot(openai_request(Some(&user_key), "unknown-model"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // Cleanup schema.
    let pool = store.pool().clone();
    pool.close().await;
    if let Ok(admin) = PgPoolOptions::new().max_connections(1).connect(&url).await {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
            .execute(&admin)
            .await;
        admin.close().await;
    }
}

/// GatewayServer wiring smoke check (no database needed).
#[tokio::test]
async fn enterprise_routes_absent_without_services() {
    let server = GatewayServer::new(
        ServerConfig::default()
            .with_cors(false)
            .with_rate_limit(1000, std::time::Duration::from_secs(60)),
        Arc::new(AgentRegistry::new()),
    );
    let app = server.build_router();
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/recharge/packages")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
