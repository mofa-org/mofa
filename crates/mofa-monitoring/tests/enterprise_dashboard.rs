//! Enterprise dashboard API integration tests.
//!
//! Requires `MOFA_TEST_DATABASE_URL` (PostgreSQL). Each test runs in a unique
//! schema which is dropped at the end; when the variable is unset the tests
//! are skipped.

#![cfg(feature = "enterprise")]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use mofa_foundation::enterprise::{EnterpriseServices, PostgresEnterpriseStore};
use mofa_kernel::enterprise::{
    BillingStatus, Currency, EnterpriseStore, Plan, PlanPeriod, TokenSource, UsageRecord,
    UsageStatus, UserRole,
};
use mofa_monitoring::{DashboardConfig, DashboardServer};
use serde_json::Value;
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn enterprise_dashboard_endpoints_are_served_by_dashboard_router() {
    let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
        return;
    };
    if url.trim().is_empty() {
        return;
    }
    let schema = format!("mofa_mon_test_{}", Uuid::now_v7().simple());
    let store = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect enterprise store");
    store.run_migrations().await.expect("enterprise migrations");
    let store = Arc::new(store);
    let services = Arc::new(EnterpriseServices::new(
        store.clone() as Arc<dyn EnterpriseStore>
    ));

    let tenant = services
        .identity
        .create_tenant(
            "Acme",
            format!("acme-{}", Uuid::now_v7().simple()),
            Currency::Cny,
        )
        .await
        .expect("create tenant");
    let plan = Plan::new(
        format!("pro-{}", Uuid::now_v7().simple()),
        "Pro",
        9900,
        Currency::Cny,
        PlanPeriod::Monthly,
        1_000_000,
        false,
    )
    .expect("build plan");
    services
        .billing
        .create_plan(plan)
        .await
        .expect("store plan");
    let user = services
        .identity
        .create_user(tenant.id, "alice@example.com", "Alice", UserRole::Member)
        .await
        .expect("create user");

    services
        .store
        .insert_usage(&UsageRecord {
            id: Uuid::now_v7(),
            request_id: format!("req-{}", Uuid::now_v7().simple()),
            tenant_id: tenant.id,
            user_id: Some(user.id),
            agent_id: Some("agent-1".to_string()),
            session_id: Some("session-1".to_string()),
            provider: "openai".to_string(),
            model: "gpt-test".to_string(),
            prompt_tokens: 10,
            completion_tokens: 5,
            cached_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: 15,
            price_id: None,
            currency: Currency::Cny,
            credit_rate_snapshot: 1_000_000,
            input_microcredits: 100,
            output_microcredits: 50,
            total_microcredits: 150,
            token_source: TokenSource::Provider,
            billing_status: BillingStatus::Settled,
            status: UsageStatus::Success,
            error_message: None,
            hold_id: None,
            occurred_at: Utc::now(),
        })
        .await
        .expect("insert usage");

    let app = DashboardServer::new(DashboardConfig::default())
        .with_enterprise(services.clone())
        .build_router();

    // Usage view reports the tenant ledger summary plus model/day groupings.
    let (status, usage) = get_json(
        &app,
        &format!("/api/costs/enterprise/usage?tenant_id={}", tenant.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{usage}");
    assert_eq!(usage["success"], true);
    assert_eq!(usage["data"]["tenant_id"], tenant.id.to_string());
    assert_eq!(usage["data"]["summary"]["total_calls"], 1);
    assert_eq!(usage["data"]["summary"]["total_tokens"], 15);
    assert_eq!(usage["data"]["summary"]["total_microcredits"], 150);
    assert_eq!(usage["data"]["by_model"][0]["key"], "gpt-test");
    assert_eq!(usage["data"]["by_model"][0]["summary"]["total_calls"], 1);
    assert_eq!(usage["data"]["by_day"].as_array().unwrap().len(), 1);

    // Quota view requires an explicit tenant scope.
    let (status, missing) = get_json(&app, "/api/costs/enterprise/quotas").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{missing}");
    assert_eq!(missing["success"], false);
    assert!(
        missing["error"]
            .as_str()
            .unwrap_or_default()
            .contains("tenant_id")
    );

    let (status, quotas) = get_json(
        &app,
        &format!("/api/costs/enterprise/quotas?tenant_id={}", tenant.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{quotas}");
    assert_eq!(quotas["data"]["tenant_id"], tenant.id.to_string());
    assert_eq!(quotas["data"]["usage"]["total_calls"], 1);
    assert!(quotas["data"]["quotas"].is_array());
    assert!(quotas["data"]["plan"].is_null());

    // Billing view lists plans and scoped tenant details.
    let (status, billing) = get_json(
        &app,
        &format!("/api/costs/enterprise/billing?tenant_id={}", tenant.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{billing}");
    assert_eq!(billing["data"]["tenant_id"], tenant.id.to_string());
    assert!(
        billing["data"]["plans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "Pro")
    );
    assert!(billing["data"]["subscriptions"].is_array());
    assert!(billing["data"]["statements"].is_array());

    // Existing cost summary now reads from the enterprise ledger.
    let (status, summary) =
        get_json(&app, &format!("/api/costs/summary?tenant_id={}", tenant.id)).await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["data"]["data_source"], "enterprise_ledger");
    assert_eq!(summary["data"]["model_count"], 1);
    assert_eq!(summary["data"]["total_tokens"], 15);
    assert_eq!(summary["data"]["total_microcredits"], 150);

    drop(app);
    drop(services);
    drop(store);
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await
        .expect("connect cleanup pool");
    sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .execute(&admin)
        .await
        .expect("drop test schema");
    admin.close().await;
}
