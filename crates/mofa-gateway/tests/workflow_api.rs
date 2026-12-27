//! End-to-end HTTP tests for the durable workflow runtime and data source API.
//!
//! Requires `MOFA_TEST_DATABASE_URL` (PostgreSQL). Each test runs in a unique
//! schema which is dropped at the end; when the variable is unset the tests
//! are skipped.

#![cfg(feature = "enterprise")]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use mofa_foundation::data::{
    MapSecretResolver, PostgresDataSourceService, PostgresDataSourceStore,
};
use mofa_foundation::enterprise::{EnterpriseServices, PostgresEnterpriseStore};
use mofa_foundation::workflow::{
    PostgresWorkflowRuntimeStore, StartRunOptions, TaskHandler, TaskHandlerFuture,
    WorkflowDefinition, WorkflowRuntime, WorkflowRuntimeStore,
};
use mofa_gateway::server::{GatewayServer, ServerConfig};
use mofa_kernel::data::DataSourceStore;
use mofa_runtime::agent::registry::AgentRegistry;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;
use uuid::Uuid;

const ADMIN_KEY: &str = "test-bootstrap-admin-key";

struct TestEnv {
    url: String,
    schema: String,
    app: axum::Router,
    runtime: Arc<WorkflowRuntime>,
    tenant_id: Uuid,
    user_id: Uuid,
    tenant_key: String,
    other_key: String,
}

async fn setup() -> Option<TestEnv> {
    let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
        return None;
    };
    if url.trim().is_empty() {
        return None;
    }
    let schema = format!("mofa_gw_wf_test_{}", Uuid::now_v7().simple());
    let enterprise_store = PostgresEnterpriseStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect enterprise store");
    enterprise_store
        .run_migrations()
        .await
        .expect("enterprise migrations");
    let enterprise_services = Arc::new(
        EnterpriseServices::new(
            Arc::new(enterprise_store) as Arc<dyn mofa_kernel::enterprise::EnterpriseStore>
        )
        .with_bootstrap_admin_key(ADMIN_KEY),
    );

    let wf_store = PostgresWorkflowRuntimeStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect workflow store");
    wf_store
        .run_migrations()
        .await
        .expect("workflow migrations");
    let wf_store = Arc::new(wf_store);
    let runtime = Arc::new(WorkflowRuntime::new(
        wf_store.clone() as Arc<dyn WorkflowRuntimeStore>
    ));
    runtime
        .engine()
        .register_function(
            "prepare",
            Arc::new(|ctx: mofa_foundation::workflow::TaskCallContext| -> TaskHandlerFuture {
                Box::pin(async move {
                    let amount = ctx.input.get("amount").and_then(Value::as_i64).unwrap_or(0);
                    let name = ctx
                        .input
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    Ok(json!({ "amount": amount * 2, "name": name, "key": ctx.idempotency_key }))
                })
            }) as TaskHandler,
        )
        .await;
    runtime
        .engine()
        .register_function(
            "finalize",
            Arc::new(
                |ctx: mofa_foundation::workflow::TaskCallContext| -> TaskHandlerFuture {
                    Box::pin(async move {
                        Ok(json!({
                            "accepted": true,
                            "review": ctx.input.get("review").cloned().unwrap_or(Value::Null),
                            "decision": ctx.input.get("decision").cloned().unwrap_or(Value::Null)
                        }))
                    })
                },
            ) as TaskHandler,
        )
        .await;

    let ds_store = PostgresDataSourceStore::connect_with_schema(&url, &schema)
        .await
        .expect("connect data source store");
    ds_store.run_migrations().await.expect("data migrations");
    let password = parse_url_password(&url);
    let mut secrets = HashMap::new();
    secrets.insert("secret:test_db".to_string(), password);
    let ds_service = Arc::new(PostgresDataSourceService::new(
        Arc::new(ds_store) as Arc<dyn DataSourceStore>,
        Arc::new(MapSecretResolver::new(secrets)),
    ));

    let server = GatewayServer::new(ServerConfig::default(), Arc::new(AgentRegistry::new()))
        .with_enterprise(enterprise_services)
        .with_workflow(runtime.clone())
        .with_data_sources(ds_service);
    let app = server.build_router();

    // Create tenant, user and keys through the enterprise HTTP API.
    let (status, tenant) = send(
        &app,
        Method::POST,
        "/api/v1/admin/tenants",
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "name": "Acme",
            "slug": format!("acme-{}", Uuid::now_v7().simple()),
            "billing_currency": "CNY"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{tenant}");
    let tenant_id = tenant["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    let (status, user) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{tenant_id}/users"),
        Some(ADMIN_KEY),
        None,
        Some(json!({ "email": "alice@example.com", "display_name": "Alice" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{user}");
    let user_id = user["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    let (status, issued) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{tenant_id}/api-keys"),
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "user_id": user_id,
            "name": "workflow key",
            "scopes": ["chat", "workflow:read", "workflow:write", "workflow:run", "data:read", "data:write"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{issued}");
    let tenant_key = issued["plaintext_key"].as_str().unwrap().to_string();

    // Second tenant for cross-tenant isolation checks.
    let (status, other_tenant) = send(
        &app,
        Method::POST,
        "/api/v1/admin/tenants",
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "name": "Other",
            "slug": format!("other-{}", Uuid::now_v7().simple()),
            "billing_currency": "CNY"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other_tenant}");
    let other_tenant_id = other_tenant["id"].as_str().unwrap();
    let (status, other_issued) = send(
        &app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{other_tenant_id}/api-keys"),
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "name": "other key",
            "scopes": ["workflow:read", "workflow:write", "workflow:run", "data:read", "data:write"]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other_issued}");
    let other_key = other_issued["plaintext_key"].as_str().unwrap().to_string();

    Some(TestEnv {
        url,
        schema,
        app,
        runtime,
        tenant_id,
        user_id,
        tenant_key,
        other_key,
    })
}

fn parse_url_password(url: &str) -> String {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .unwrap_or(url);
    let (creds, _host) = rest.split_once('@').expect("credentials in test url");
    let (_user, password) = creds.split_once(':').expect("password in test url");
    password.to_string()
}

fn parse_url_host_port_db(url: &str) -> (String, u16, String, String) {
    let rest = url
        .strip_prefix("postgres://")
        .or_else(|| url.strip_prefix("postgresql://"))
        .unwrap_or(url);
    let (creds, hostpart) = rest.split_once('@').expect("credentials in test url");
    let (username, _password) = creds.split_once(':').expect("password in test url");
    let (hostport, database) = hostpart.split_once('/').expect("database in test url");
    let (host, port) = hostport
        .rsplit_once(':')
        .map(|(h, p)| (h.to_string(), p.parse::<u16>().unwrap_or(5432)))
        .unwrap_or((hostport.to_string(), 5432));
    (username.to_string(), port, host, database.to_string())
}

async fn cleanup(env: &TestEnv) {
    env.runtime.store();
    if let Ok(admin) = PgPoolOptions::new()
        .max_connections(1)
        .connect(&env.url)
        .await
    {
        let _ = sqlx::query(&format!("DROP SCHEMA IF EXISTS {} CASCADE", env.schema))
            .execute(&admin)
            .await;
        admin.close().await;
    }
}

async fn send(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let has_body = body.is_some();
    let body_text = body.map(|b| b.to_string());
    let content_type = content_type.or(if has_body {
        Some("application/json")
    } else {
        None
    });
    let (status, _headers, bytes) =
        send_raw(app, method, uri, token, content_type, body_text).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_raw(
    app: &axum::Router,
    method: Method,
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: Option<String>,
) -> (StatusCode, axum::http::HeaderMap, bytes::Bytes) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    let request = match body {
        Some(body) => builder.body(Body::from(body)).unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, headers, bytes)
}

const DEFINITION_YAML: &str = r#"
metadata:
  id: invoice-review
  name: Invoice Review
  version: "1.0.0"
config:
  input_schema:
    type: object
    required: [amount, name]
    properties:
      amount:
        type: integer
      name:
        type: string
  output_schema:
    type: object
    required: [accepted]
nodes:
  - type: start
    id: start
  - type: task
    id: prepare
    name: Prepare
    executor_type: function
    function: prepare
    config:
      output_schema:
        type: object
        required: [amount, name]
  - type: condition
    id: check
    name: Amount check
    condition:
      condition_type: expression
      expr: "input.amount >= 10"
  - type: task
    id: reject
    name: Reject
    executor_type: none
  - type: wait
    id: approve
    name: Manager approval
    event_type: manager.approval
  - type: task
    id: finalize
    name: Finalize
    executor_type: function
    function: finalize
  - type: end
    id: end
edges:
  - from: start
    to: prepare
  - from: prepare
    to: check
  - from: check
    to: approve
    condition: "true"
  - from: check
    to: reject
    condition: "false"
  - from: reject
    to: end
  - from: approve
    to: finalize
  - from: finalize
    to: end
"#;

#[tokio::test]
async fn workflow_and_data_source_http_closed_loop() {
    let Some(env) = setup().await else {
        return;
    };
    let app = &env.app;
    let key = env.tenant_key.as_str();

    // 401 without a key, 403 with an unrelated scope.
    let (status, _) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions",
        None,
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, chat_issued) = send(
        app,
        Method::POST,
        &format!("/api/v1/admin/tenants/{}/api-keys", env.tenant_id),
        Some(ADMIN_KEY),
        None,
        Some(json!({ "user_id": env.user_id, "name": "chat only", "scopes": ["chat"] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{chat_issued}");
    let chat_key = chat_issued["plaintext_key"].as_str().unwrap();
    let (status, _) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions",
        Some(chat_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Save a definition from YAML.
    let (status, _headers, saved) = send_raw(
        app,
        Method::POST,
        "/api/v1/workflows/definitions",
        Some(key),
        Some("application/yaml"),
        Some(DEFINITION_YAML.to_string()),
    )
    .await;
    let saved: Value = serde_json::from_slice(&saved).unwrap();
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["workflow_id"], "invoice-review");
    assert_eq!(saved["version"], "1.0.0");

    // Invalid YAML definition is rejected with 400.
    let (status, _headers, bad) = send_raw(
        app,
        Method::POST,
        "/api/v1/workflows/definitions",
        Some(key),
        Some("application/yaml"),
        Some(
            "metadata:\n  id: bad\n  name: Bad\nnodes:\n  - type: start\n    id: start\n"
                .to_string(),
        ),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "{}",
        String::from_utf8_lossy(&bad)
    );

    let (status, list) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().unwrap().len(), 1);
    let (status, got) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions/invoice-review",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["workflow_id"], "invoice-review");
    let (status, _) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions/missing",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Cross-tenant access is forbidden/not-found.
    let (status, _) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/definitions?tenant_id={}", env.tenant_id),
        Some(&env.other_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        app,
        Method::GET,
        "/api/v1/workflows/definitions/invoice-review",
        Some(&env.other_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Input schema validation fails before a run is created.
    let (status, invalid) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(json!({ "input": { "amount": "oops" } })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}");

    // Start a run that pauses on the approval wait node.
    let start_body = json!({
        "input": { "amount": 25, "name": "Acme" },
        "idempotency_key": "inv-100"
    });
    let (status, started) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(start_body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{started}");
    assert_eq!(started["replayed"], false);
    assert_eq!(started["run"]["status"], "paused", "{started}");
    assert_eq!(started["run"]["current_node_id"], "approve");
    let run_id = started["run"]["id"].as_str().unwrap().to_string();

    // Idempotency replay returns the same run; changed input conflicts.
    let (status, replay) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(start_body),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["run"]["id"], run_id);
    let (status, conflict) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(json!({
            "input": { "amount": 30, "name": "Acme" },
            "idempotency_key": "inv-100"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{conflict}");

    // Cross-tenant run access is not found.
    let (status, _) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/runs/{run_id}"),
        Some(&env.other_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Node runs and checkpoint expose the paused wait node.
    let (status, nodes) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/runs/{run_id}/nodes"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{nodes}");
    let approve = nodes
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["node_id"] == "approve")
        .expect("approve node run");
    assert_eq!(approve["status"], "waiting");
    let (status, checkpoint) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/runs/{run_id}/checkpoint"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{checkpoint}");
    assert_eq!(checkpoint["waiting_node_id"], "approve");

    // Events list covers the pause lifecycle.
    let (status, events) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/runs/{run_id}/events"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let event_types: Vec<&str> = events
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["event_type"].as_str())
        .collect();
    assert!(event_types.contains(&"run_created"), "{event_types:?}");
    assert!(event_types.contains(&"node_waiting"), "{event_types:?}");
    assert!(event_types.contains(&"run_paused"), "{event_types:?}");

    // Webhook rejects the wrong event type and resumes on the matching type.
    let (status, wrong) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{run_id}/webhook"),
        Some(key),
        None,
        Some(json!({
            "event_type": "finance.approval",
            "input": { "decision": "approved" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong}");
    let (status, resumed) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{run_id}/webhook"),
        Some(key),
        None,
        Some(json!({
            "event_type": "manager.approval",
            "input": { "decision": "approved", "review": "ok" }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "completed", "{resumed}");
    assert_eq!(resumed["output"]["accepted"], true);
    assert_eq!(resumed["output"]["decision"], "approved");

    // SSE stream replays terminal run events and closes.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(format!("/api/v1/workflows/runs/{run_id}/events/stream"))
                .header(header::AUTHORIZATION, format!("Bearer {key}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let ct = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(ct.starts_with("text/event-stream"), "{ct}");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = String::from_utf8_lossy(&body);
    assert!(body.contains("event: run_completed"), "{body}");
    assert!(body.contains("event: node_completed"), "{body}");

    // Resume on a completed run conflicts.
    let (status, _) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{run_id}/resume"),
        Some(key),
        None,
        Some(json!({ "input": { "decision": "again" } })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Start, pause, resume explicitly, then test cancellation on another run.
    let (status, second) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(json!({
            "input": { "amount": 12, "name": "Globex" },
            "idempotency_key": "inv-101"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    let second_id = second["run"]["id"].as_str().unwrap().to_string();
    assert_eq!(second["run"]["status"], "paused");
    let (status, resumed) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{second_id}/resume"),
        Some(key),
        None,
        Some(json!({ "input": { "decision": "approve" } })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "completed");

    let (status, third) = send(
        app,
        Method::POST,
        "/api/v1/workflows/invoice-review/runs",
        Some(key),
        None,
        Some(json!({
            "input": { "amount": 11, "name": "Initech" },
            "idempotency_key": "inv-102"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{third}");
    let third_id = third["run"]["id"].as_str().unwrap().to_string();
    let (status, cancelled) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{third_id}/cancel"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "cancelled");
    let (status, _) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{third_id}/cancel"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{third_id}/resume"),
        Some(key),
        None,
        Some(json!({ "input": { "decision": "approve" } })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, runs) = send(
        app,
        Method::GET,
        "/api/v1/workflows/runs?status=cancelled",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(runs[0]["id"], third_id);

    // ── Data source API ──────────────────────────────────────────────────
    let (status, _) = send(app, Method::GET, "/api/v1/data-sources", None, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(
        app,
        Method::GET,
        "/api/v1/data-sources",
        Some(chat_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (username, port, host, database) = parse_url_host_port_db(&env.url);
    // Plaintext credentials are rejected.
    let (status, rejected) = send(
        app,
        Method::POST,
        "/api/v1/data-sources",
        Some(key),
        None,
        Some(json!({
            "name": "bad",
            "host": host,
            "port": port,
            "database": database,
            "username": username,
            "credential_ref": "postgres://user:password@host/db"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{rejected}");

    let (status, created) = send(
        app,
        Method::POST,
        "/api/v1/data-sources",
        Some(key),
        None,
        Some(json!({
            "name": "primary",
            "host": host,
            "port": port,
            "database": database,
            "username": username,
            "credential_ref": "secret:test_db",
            "max_connections": 3,
            "statement_timeout_ms": 5000,
            "max_rows": 50,
            "allow_write": false
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let ds_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(created["credential_ref"], "secret:test_db");
    assert!(created.get("password").is_none());
    assert!(!created.to_string().contains(&parse_url_password(&env.url)));

    let (status, listed) = send(
        app,
        Method::GET,
        "/api/v1/data-sources",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(listed.as_array().unwrap().len(), 1);
    let (status, got) = send(
        app,
        Method::GET,
        &format!("/api/v1/data-sources/{ds_id}"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["name"], "primary");
    let (status, _) = send(
        app,
        Method::GET,
        &format!("/api/v1/data-sources/{ds_id}"),
        Some(&env.other_key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, introspected) = send(
        app,
        Method::GET,
        &format!("/api/v1/data-sources/{ds_id}/schema"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{introspected}");
    assert!(introspected.is_array());

    let (status, query) = send(
        app,
        Method::POST,
        &format!("/api/v1/data-sources/{ds_id}/query"),
        Some(key),
        None,
        Some(json!({
            "query": "SELECT $1::int AS value, $2::text AS label",
            "params": [7, "seven"],
            "mode": "read"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{query}");
    assert_eq!(query["row_count"], 1);
    assert_eq!(query["rows"][0]["value"], 7);
    assert_eq!(query["rows"][0]["label"], "seven");

    // Write statement against a read-only data source is forbidden.
    let (status, denied) = send(
        app,
        Method::POST,
        &format!("/api/v1/data-sources/{ds_id}/query"),
        Some(key),
        None,
        Some(json!({
            "query": "CREATE TABLE should_not_exist (id int)",
            "mode": "write"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");

    // Update limits and verify.
    let (status, updated) = send(
        app,
        Method::PUT,
        &format!("/api/v1/data-sources/{ds_id}"),
        Some(key),
        None,
        Some(json!({ "max_rows": 20, "enabled": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["max_rows"], 20);

    let (status, _) = send(
        app,
        Method::DELETE,
        &format!("/api/v1/data-sources/{ds_id}"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = send(
        app,
        Method::GET,
        &format!("/api/v1/data-sources/{ds_id}"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    cleanup(&env).await;
}

#[tokio::test]
async fn workflow_versions_replay_audit_and_quotas() {
    let Some(env) = setup().await else {
        return;
    };
    let app = &env.app;
    let key = env.tenant_key.as_str();
    let tenant_id = env.tenant_id.to_string();

    let definition = |version: &str| {
        json!({
            "metadata": {
                "id": "simple-flow",
                "name": "Simple Flow",
                "version": version
            },
            "nodes": [
                { "type": "start", "id": "start" },
                { "type": "end", "id": "end" }
            ],
            "edges": [
                { "from": "start", "to": "end" }
            ]
        })
    };

    // Save version 1 and create version 2 through the version API.
    let (status, saved) = send(
        app,
        Method::POST,
        "/api/v1/workflows/definitions",
        Some(key),
        None,
        Some(definition("1")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{saved}");
    assert_eq!(saved["version"], "1");

    let (status, created) = send(
        app,
        Method::POST,
        "/api/v1/workflows/simple-flow/versions",
        Some(key),
        None,
        Some(json!({ "version": "2", "definition": definition("2") })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["version"], "2");

    // Newest saved version is active while both versions are listed.
    let (status, versions) = send(
        app,
        Method::GET,
        "/api/v1/workflows/simple-flow/versions",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{versions}");
    let versions = versions.as_array().unwrap();
    assert_eq!(versions.len(), 2, "{versions:?}");
    assert_eq!(
        versions.iter().find(|v| v["version"] == "2").unwrap()["active"],
        true
    );
    assert_eq!(
        versions.iter().find(|v| v["version"] == "1").unwrap()["active"],
        false
    );

    // Explicit activation switches the default version used by new runs.
    let (status, activated) = send(
        app,
        Method::POST,
        "/api/v1/workflows/simple-flow/versions/1/activate",
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    assert_eq!(activated["version"], "1");
    assert_eq!(activated["active"], true);

    let (status, run_result) = send(
        app,
        Method::POST,
        "/api/v1/workflows/simple-flow/runs",
        Some(key),
        None,
        Some(json!({ "input": { "amount": 42 }, "idempotency_key": "simple-1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{run_result}");
    assert_eq!(run_result["run"]["workflow_version"], "1");
    assert_eq!(run_result["run"]["status"], "completed");
    let source_run_id = run_result["run"]["id"].as_str().unwrap().to_string();

    // Replay the run with another version and idempotency key.
    let (status, replay) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{source_run_id}/replay"),
        Some(key),
        None,
        Some(json!({
            "version": "2",
            "idempotency_key": "simple-replay-1",
            "wait": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{replay}");
    assert_eq!(replay["source_run_id"], source_run_id);
    assert_eq!(replay["replayed"], false);
    assert_eq!(replay["run"]["workflow_version"], "2");
    assert_eq!(replay["run"]["status"], "completed");
    let replay_run_id = replay["run"]["id"].as_str().unwrap().to_string();
    assert_ne!(replay_run_id, source_run_id);

    // Repeating the replay idempotency key returns the same run.
    let (status, replay_again) = send(
        app,
        Method::POST,
        &format!("/api/v1/workflows/runs/{source_run_id}/replay"),
        Some(key),
        None,
        Some(json!({
            "version": "2",
            "idempotency_key": "simple-replay-1",
            "wait": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay_again}");
    assert_eq!(replay_again["replayed"], true);
    assert_eq!(replay_again["run"]["id"], replay_run_id);

    // Source run events include the replay marker.
    let (status, events) = send(
        app,
        Method::GET,
        &format!("/api/v1/workflows/runs/{source_run_id}/events"),
        Some(key),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{events}");
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["event_type"] == "run_replayed"),
        "{events}"
    );

    // Audit logs are queryable with structured filters.
    let (status, audits) = send(
        app,
        Method::GET,
        &format!(
            "/api/v1/admin/audit-logs?tenant_id={tenant_id}&action=workflow.version.activate&resource_type=workflow_definition&resource_id=simple-flow@1"
        ),
        Some(ADMIN_KEY),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{audits}");
    let audits = audits.as_array().unwrap();
    assert!(
        !audits.is_empty(),
        "expected workflow.version.activate audit"
    );
    assert!(
        audits
            .iter()
            .all(|a| a["action"] == "workflow.version.activate")
    );
    let (status, replay_audits) = send(
        app,
        Method::GET,
        &format!(
            "/api/v1/admin/audit-logs?tenant_id={tenant_id}&resource_type=workflow_run&action=workflow.run.replay"
        ),
        Some(ADMIN_KEY),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay_audits}");
    assert!(!replay_audits.as_array().unwrap().is_empty());

    // Budget quota reporting and enforcement.
    let (status, budget) = send(
        app,
        Method::POST,
        "/api/v1/admin/budgets",
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "tenant_id": tenant_id,
            "scope_type": "tenant",
            "scope_id": tenant_id,
            "period": "monthly",
            "max_microcredits": 1_000_000,
            "max_tokens": 100
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{budget}");

    let (status, quotas) = send(app, Method::GET, "/api/v1/quotas", Some(key), None, None).await;
    assert_eq!(status, StatusCode::OK, "{quotas}");
    assert_eq!(quotas["tenant_id"], tenant_id);
    let quota_rows = quotas["quotas"].as_array().unwrap();
    assert_eq!(quota_rows.len(), 1, "{quotas}");
    assert_eq!(quota_rows[0]["max_tokens"], 100);
    assert_eq!(quota_rows[0]["remaining_tokens"], 100);
    assert_eq!(quota_rows[0]["tokens_exceeded"], false);

    let (status, allowed) = send(
        app,
        Method::POST,
        "/api/v1/quotas/check",
        Some(key),
        None,
        Some(json!({ "requested_microcredits": 100, "requested_tokens": 10 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{allowed}");
    assert_eq!(allowed["allowed"], true);

    let (status, denied) = send(
        app,
        Method::POST,
        "/api/v1/quotas/check",
        Some(key),
        None,
        Some(json!({ "requested_microcredits": 100, "requested_tokens": 101 })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{denied}");

    // Subscription plan quota limits surface in the quota summary.
    let plan_code = format!("pro-{}", Uuid::now_v7().simple());
    let (status, plan) = send(
        app,
        Method::POST,
        "/api/v1/admin/plans",
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "code": plan_code,
            "name": "Pro",
            "price_minor": 0,
            "currency": "CNY",
            "period": "monthly",
            "included_microcredits": 5_000_000,
            "overage_allowed": false,
            "quota_limits": { "workflows": 10 }
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{plan}");
    let (status, subscription) = send(
        app,
        Method::POST,
        "/api/v1/subscriptions",
        Some(ADMIN_KEY),
        None,
        Some(json!({
            "tenant_id": tenant_id,
            "plan_code": plan_code,
            "auto_renew": true
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{subscription}");

    let (status, quotas) = send(app, Method::GET, "/api/v1/quotas", Some(key), None, None).await;
    assert_eq!(status, StatusCode::OK, "{quotas}");
    assert_eq!(quotas["plan"]["plan_code"], plan_code);
    assert_eq!(quotas["plan"]["quota_limits"]["workflows"], 10);

    let (status, admin_quotas) = send(
        app,
        Method::GET,
        &format!("/api/v1/admin/quotas?tenant_id={tenant_id}"),
        Some(ADMIN_KEY),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{admin_quotas}");
    assert_eq!(admin_quotas["tenant_id"], tenant_id);

    cleanup(&env).await;
}

#[tokio::test]
async fn workflow_routes_report_not_configured_without_services() {
    let app =
        GatewayServer::new(ServerConfig::default(), Arc::new(AgentRegistry::new())).build_router();
    let (status, body) = send(
        &app,
        Method::GET,
        "/api/v1/workflows/definitions",
        Some("some-key"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    let (status, body) = send(
        &app,
        Method::GET,
        "/api/v1/data-sources",
        Some("some-key"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
}

#[allow(dead_code)]
fn _type_assertions(
    _runtime: &WorkflowRuntime,
    _def: &WorkflowDefinition,
    _options: StartRunOptions,
    _: &Mutex<()>,
) {
}
