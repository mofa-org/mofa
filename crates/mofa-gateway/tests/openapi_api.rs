//! OpenAPI contract endpoint tests.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use mofa_gateway::server::{GatewayServer, ServerConfig};
use mofa_runtime::agent::registry::AgentRegistry;
use serde_json::Value;
use tower::ServiceExt;

#[tokio::test]
async fn openapi_document_is_public_and_lists_core_surfaces() {
    let app =
        GatewayServer::new(ServerConfig::default(), Arc::new(AgentRegistry::new())).build_router();

    for path in ["/api/v1/openapi.json", "/openapi.json"] {
        let request = Request::builder()
            .method(Method::GET)
            .uri(path)
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let doc: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["openapi"], "3.1.0");
        assert_eq!(doc["info"]["version"], "1.0.0");
        let paths = doc["paths"].as_object().unwrap();
        for expected in [
            "/api/v1/quotas",
            "/api/v1/admin/credits/grant",
            "/api/v1/admin/credits/adjust",
            "/api/v1/workflows/{workflow_id}/versions",
            "/api/v1/workflows/runs/{run_id}/replay",
            "/api/v1/workflows/runs/{run_id}/events/stream",
            "/api/v1/data-sources/{id}/query",
            "/api/v1/payments/webhooks/{channel}",
            "/api/v1/admin/audit-logs",
        ] {
            assert!(paths.contains_key(expected), "missing path {expected}");
        }
        assert_eq!(
            paths["/api/v1/admin/credits/grant"]["post"]["operationId"],
            "grantCredits"
        );
        assert_eq!(
            paths["/api/v1/admin/credits/adjust"]["post"]["operationId"],
            "adjustCredits"
        );
        let schemas = doc["components"]["schemas"].as_object().unwrap();
        for schema in [
            "WorkflowRun",
            "WorkflowVersionInfo",
            "QuotaSummary",
            "Error",
        ] {
            assert!(schemas.contains_key(schema), "missing schema {schema}");
        }
    }
}

#[test]
fn openapi_document_is_deterministic() {
    let first = mofa_gateway::openapi::openapi_document();
    let second = mofa_gateway::openapi::openapi_document();
    assert_eq!(
        serde_json::to_string(&first).unwrap(),
        serde_json::to_string(&second).unwrap()
    );
}

#[test]
fn openapi_document_refs_resolve_and_operation_ids_are_unique() {
    let doc = mofa_gateway::openapi::openapi_document();
    let mut refs = Vec::new();
    collect_refs(&doc, &mut refs);
    for reference in refs {
        let pointer = reference
            .strip_prefix('#')
            .unwrap_or_else(|| panic!("external ref not allowed: {reference}"));
        let target = doc
            .pointer(pointer)
            .unwrap_or_else(|| panic!("dangling OpenAPI $ref: {reference}"));
        assert!(
            target.is_object(),
            "ref {reference} should target an object"
        );
    }

    let mut operation_ids = std::collections::HashSet::new();
    for (path, item) in doc["paths"].as_object().expect("paths object") {
        assert!(
            !item.as_object().expect("path item").is_empty(),
            "empty path {path}"
        );
        for method in ["get", "post", "put", "patch", "delete"] {
            let Some(operation) = item.get(method) else {
                continue;
            };
            let operation_id = operation["operationId"]
                .as_str()
                .unwrap_or_else(|| panic!("{method} {path} missing operationId"));
            assert!(
                operation_ids.insert(operation_id.to_string()),
                "duplicate operationId {operation_id}"
            );
            assert!(
                operation["responses"]
                    .as_object()
                    .is_some_and(|r| !r.is_empty()),
                "{method} {path} missing responses"
            );
        }
    }
}

fn collect_refs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                out.push(reference.to_string());
            }
            for child in map.values() {
                collect_refs(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_refs(child, out);
            }
        }
        _ => {}
    }
}
