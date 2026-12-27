//! Stable OpenAPI 3.1 description of the MoFA control-plane HTTP API.
//!
//! The document is generated deterministically from Rust constants (no build
//! time codegen) and served at `GET /api/v1/openapi.json` (also
//! `GET /openapi.json`). Paths cover the enterprise billing/identity API,
//! quotas, the durable workflow runtime and tenant data sources.

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

/// Semantic version of the published API contract.
pub const API_VERSION: &str = "1.0.0";

/// Build the stable OpenAPI 3.1 document.
pub fn openapi_document() -> Value {
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "MoFA Control Plane API",
            "version": API_VERSION,
            "description": "Enterprise identity, billing, quota, durable workflow runtime and tenant data source API.",
        },
        "servers": [
            { "url": "/", "description": "Current gateway" }
        ],
        "tags": [
            { "name": "openapi", "description": "API contract" },
            { "name": "identity", "description": "Tenants, users and API keys" },
            { "name": "pricing", "description": "Model price rules and credit conversion" },
            { "name": "billing", "description": "Credits, budgets, plans, subscriptions and statements" },
            { "name": "usage", "description": "Usage ledger, reports and quotas" },
            { "name": "recharge", "description": "Recharge packages, orders and payments" },
            { "name": "workflow", "description": "Durable workflow definitions, versions, runs and events" },
            { "name": "data-sources", "description": "Tenant-scoped PostgreSQL data sources" }
        ],
        "paths": paths(),
        "components": components(),
        "security": [{ "bearerAuth": [] }, { "apiKeyAuth": [] }],
    })
}

fn paths() -> Value {
    let mut paths = serde_json::Map::new();
    let mut add = |path: &str, item: Value| {
        paths.insert(path.to_string(), item);
    };

    add(
        "/api/v1/openapi.json",
        json!({
            "get": operation(
                "getOpenApi",
                "OpenAPI contract",
                "openapi",
                false,
                None,
                Some(json_ref("OpenApiDocument")),
            )
        }),
    );
    add(
        "/openapi.json",
        json!({
            "get": operation(
                "getOpenApiAlias",
                "OpenAPI contract (alias)",
                "openapi",
                false,
                None,
                Some(json_ref("OpenApiDocument")),
            )
        }),
    );

    // Identity
    add(
        "/api/v1/admin/tenants",
        json!({
            "get": operation("listTenants", "List tenants", "identity", true, None, Some(array_ref("Tenant"))),
            "post": operation("createTenant", "Create tenant", "identity", true, Some(json_ref("CreateTenantRequest")), Some(json_ref("Tenant"))),
        }),
    );
    add(
        "/api/v1/admin/tenants/{id}",
        json!({
            "get": operation("getTenant", "Get tenant", "identity", true, None, Some(json_ref("Tenant"))),
            "patch": operation("updateTenant", "Update tenant", "identity", true, Some(json_ref("UpdateTenantRequest")), Some(json_ref("Tenant"))),
        }),
    );
    add(
        "/api/v1/admin/tenants/{id}/users",
        json!({
            "get": operation("listUsers", "List tenant users", "identity", true, None, Some(array_ref("UserAccount"))),
            "post": operation("createUser", "Create user", "identity", true, Some(json_ref("CreateUserRequest")), Some(json_ref("UserAccount"))),
        }),
    );
    add(
        "/api/v1/admin/users/{id}",
        json!({
            "get": operation("getUser", "Get user", "identity", true, None, Some(json_ref("UserAccount"))),
            "patch": operation("updateUser", "Update user", "identity", true, Some(json_ref("UpdateUserRequest")), Some(json_ref("UserAccount"))),
        }),
    );
    add(
        "/api/v1/admin/tenants/{id}/api-keys",
        json!({
            "get": operation("listApiKeys", "List API keys", "identity", true, None, Some(array_ref("ApiKey"))),
            "post": operation("createApiKey", "Issue API key (plaintext returned once)", "identity", true, Some(json_ref("CreateApiKeyRequest")), Some(json_ref("IssuedApiKeyResponse"))),
        }),
    );
    add(
        "/api/v1/admin/api-keys/{id}/revoke",
        json!({
            "post": operation("revokeApiKey", "Revoke API key", "identity", true, None, Some(json_ref("ApiKey"))),
        }),
    );
    add(
        "/api/v1/admin/audit-logs",
        json!({
            "get": operation("listAuditLogs", "List audit logs", "identity", true, None, Some(array_ref("AuditLog"))),
        }),
    );

    // Pricing and credits
    add(
        "/api/v1/admin/pricing/rules",
        json!({
            "get": operation("listPriceRules", "List price rules", "pricing", true, None, Some(array_ref("PriceRule"))),
            "post": operation("createPriceRule", "Create price rule", "pricing", true, Some(json_ref("CreatePriceRuleRequest")), Some(json_ref("PriceRule"))),
        }),
    );
    add(
        "/api/v1/admin/pricing/rules/{id}",
        json!({
            "get": operation("getPriceRule", "Get price rule", "pricing", true, None, Some(json_ref("PriceRule"))),
            "put": operation("updatePriceRule", "Update price rule", "pricing", true, Some(json_ref("PriceRule")), Some(json_ref("PriceRule"))),
            "delete": operation("deletePriceRule", "Delete price rule", "pricing", true, None, None),
        }),
    );
    add(
        "/api/v1/admin/pricing/credit-rates",
        json!({
            "get": operation("listCreditRates", "List credit conversion rates", "pricing", true, None, Some(array_ref("CreditRate"))),
            "post": operation("createCreditRate", "Create credit conversion rate", "pricing", true, Some(json_ref("CreditRate")), Some(json_ref("CreditRate"))),
        }),
    );
    add(
        "/api/v1/credits/balance",
        json!({
            "get": operation("getCreditBalance", "Get credit balance", "billing", true, None, Some(json_ref("CreditAccount"))),
        }),
    );
    add(
        "/api/v1/credits/transactions",
        json!({
            "get": operation("listCreditTransactions", "List credit ledger entries", "billing", true, None, Some(array_ref("CreditTransaction"))),
        }),
    );
    add(
        "/api/v1/admin/credits/grant",
        json!({
            "post": operation("grantCredits", "Grant credits to a tenant or user account", "billing", true, Some(json_ref("CreditGrantRequest")), Some(json_ref("CreditTransaction"))),
        }),
    );
    add(
        "/api/v1/admin/credits/adjust",
        json!({
            "post": operation("adjustCredits", "Adjust credits on a tenant or user account", "billing", true, Some(json_ref("CreditGrantRequest")), Some(json_ref("CreditTransaction"))),
        }),
    );

    // Budgets, quotas and usage
    add(
        "/api/v1/admin/budgets",
        json!({
            "get": operation("listBudgets", "List budget rules", "billing", true, None, Some(array_ref("BudgetRule"))),
            "post": operation("upsertBudget", "Create or replace budget rule", "billing", true, Some(json_ref("BudgetRule")), Some(json_ref("BudgetRule"))),
        }),
    );
    add(
        "/api/v1/admin/budgets/{id}",
        json!({
            "delete": operation("deleteBudget", "Delete budget rule", "billing", true, None, None),
        }),
    );
    add(
        "/api/v1/quotas",
        json!({
            "get": operation("getQuotas", "Current tenant quota status", "usage", true, None, Some(json_ref("QuotaSummary"))),
        }),
    );
    add(
        "/api/v1/quotas/check",
        json!({
            "post": operation("checkQuota", "Check whether a call fits within budget quotas", "usage", true, Some(json_ref("QuotaCheckRequest")), Some(json_ref("QuotaCheckResponse"))),
        }),
    );
    add(
        "/api/v1/admin/quotas",
        json!({
            "get": operation("adminGetQuotas", "Quota status for a tenant (admin)", "usage", true, None, Some(json_ref("QuotaSummary"))),
        }),
    );
    add(
        "/api/v1/admin/usage",
        json!({
            "get": operation("listUsage", "List usage records", "usage", true, None, Some(array_ref("UsageRecord"))),
        }),
    );
    add(
        "/api/v1/admin/usage/summary",
        json!({
            "get": operation("usageSummary", "Usage summary", "usage", true, None, Some(json_ref("UsageSummary"))),
        }),
    );
    add(
        "/api/v1/admin/reports/usage",
        json!({
            "get": operation("usageReport", "Grouped usage report", "usage", true, None, Some(json_ref("UsageReport"))),
        }),
    );

    // Plans, subscriptions, statements
    add(
        "/api/v1/admin/plans",
        json!({
            "get": operation("listPlans", "List plans", "billing", true, None, Some(array_ref("Plan"))),
            "post": operation("createPlan", "Create plan", "billing", true, Some(json_ref("Plan")), Some(json_ref("Plan"))),
        }),
    );
    add(
        "/api/v1/admin/plans/{id}",
        json!({
            "get": operation("getPlan", "Get plan", "billing", true, None, Some(json_ref("Plan"))),
            "put": operation("updatePlan", "Update plan", "billing", true, Some(json_ref("Plan")), Some(json_ref("Plan"))),
        }),
    );
    add(
        "/api/v1/subscriptions",
        json!({
            "get": operation("listSubscriptions", "List subscriptions", "billing", true, None, Some(array_ref("Subscription"))),
            "post": operation("createSubscription", "Subscribe to a plan", "billing", true, None, Some(json_ref("Subscription"))),
        }),
    );
    add(
        "/api/v1/subscriptions/{id}",
        json!({
            "get": operation("getSubscription", "Get subscription", "billing", true, None, Some(json_ref("Subscription"))),
        }),
    );
    add(
        "/api/v1/subscriptions/{id}/renew",
        json!({
            "post": operation("renewSubscription", "Renew subscription", "billing", true, None, Some(json_ref("Subscription"))),
        }),
    );
    add(
        "/api/v1/subscriptions/{id}/cancel",
        json!({
            "post": operation("cancelSubscription", "Cancel subscription", "billing", true, None, Some(json_ref("Subscription"))),
        }),
    );
    add(
        "/api/v1/admin/statements",
        json!({
            "get": operation("listStatements", "List billing statements", "billing", true, None, Some(array_ref("BillingStatement"))),
            "post": operation("generateStatement", "Generate billing statement", "billing", true, None, Some(json_ref("BillingStatement"))),
        }),
    );
    add(
        "/api/v1/admin/statements/{id}",
        json!({
            "get": operation("getStatement", "Get billing statement", "billing", true, None, Some(json_ref("BillingStatement"))),
        }),
    );
    add(
        "/api/v1/admin/statements/{id}/lines",
        json!({
            "get": operation("statementLines", "List statement lines", "billing", true, None, Some(array_ref("InvoiceLine"))),
        }),
    );
    add(
        "/api/v1/admin/statements/{id}/issue",
        json!({
            "post": operation("issueStatement", "Issue statement", "billing", true, None, Some(json_ref("BillingStatement"))),
        }),
    );
    add(
        "/api/v1/admin/statements/{id}/pay",
        json!({
            "post": operation("payStatement", "Mark statement paid", "billing", true, None, Some(json_ref("BillingStatement"))),
        }),
    );
    add(
        "/api/v1/admin/statements/{id}/void",
        json!({
            "post": operation("voidStatement", "Void statement", "billing", true, None, Some(json_ref("BillingStatement"))),
        }),
    );

    // Recharge and payments
    add(
        "/api/v1/recharge/packages",
        json!({
            "get": operation("listRechargePackages", "List enabled recharge packages", "recharge", true, None, Some(array_ref("CreditPackage"))),
        }),
    );
    add(
        "/api/v1/recharge/orders",
        json!({
            "get": operation("listRechargeOrders", "List recharge orders", "recharge", true, None, Some(array_ref("RechargeOrder"))),
            "post": operation("createRechargeOrder", "Create recharge order", "recharge", true, None, Some(json_ref("RechargeOrderResponse"))),
        }),
    );
    add(
        "/api/v1/recharge/orders/{order_no}",
        json!({
            "get": operation("getRechargeOrder", "Get recharge order", "recharge", true, None, Some(json_ref("RechargeOrder"))),
        }),
    );
    add(
        "/api/v1/admin/recharge/packages",
        json!({
            "get": operation("listAllRechargePackages", "List all recharge packages", "recharge", true, None, Some(array_ref("CreditPackage"))),
            "post": operation("createRechargePackage", "Create recharge package", "recharge", true, None, Some(json_ref("CreditPackage"))),
        }),
    );
    add(
        "/api/v1/admin/recharge/packages/{id}",
        json!({
            "put": operation("updateRechargePackage", "Update recharge package", "recharge", true, None, Some(json_ref("CreditPackage"))),
        }),
    );
    add(
        "/api/v1/admin/recharge/orders/{order_no}/refund",
        json!({
            "post": operation("refundRechargeOrder", "Refund recharge order", "recharge", true, None, Some(json_ref("RechargeOrder"))),
        }),
    );
    add(
        "/api/v1/admin/recharge/orders/{order_no}/reconcile",
        json!({
            "post": operation("reconcileRechargeOrder", "Reconcile recharge order", "recharge", true, None, Some(json_ref("RechargeOrder"))),
        }),
    );
    add(
        "/api/v1/admin/recharge/orders/{order_no}/expire",
        json!({
            "post": operation("expireRechargeOrder", "Expire unpaid recharge order", "recharge", true, None, Some(json_ref("RechargeOrder"))),
        }),
    );
    add(
        "/api/v1/admin/payment/channels",
        json!({
            "get": operation("listPaymentChannels", "List payment channel settings", "recharge", true, None, Some(array_ref("PaymentChannelSetting"))),
            "put": operation("savePaymentChannel", "Save payment channel setting", "recharge", true, Some(json_ref("PaymentChannelSetting")), Some(json_ref("PaymentChannelSetting"))),
        }),
    );
    add(
        "/api/v1/payments/webhooks/{channel}",
        json!({
            "post": operation_unauthenticated("paymentWebhook", "Payment channel webhook", "recharge", None, Some(json_ref("WebhookOutcome"))),
        }),
    );

    // Workflow definitions and versions
    add(
        "/api/v1/workflows/definitions",
        json!({
            "get": operation("listWorkflowDefinitions", "List workflow definitions", "workflow", true, None, Some(array_ref("WorkflowDefinitionRecord"))),
            "post": operation("saveWorkflowDefinition", "Create or update a workflow definition (JSON, YAML or TOML)", "workflow", true, None, Some(json_ref("WorkflowDefinitionRecord"))),
        }),
    );
    add(
        "/api/v1/workflows/definitions/{workflow_id}",
        json!({
            "get": operation("getWorkflowDefinition", "Get active or specific workflow definition version", "workflow", true, None, Some(json_ref("WorkflowDefinitionRecord"))),
        }),
    );
    add(
        "/api/v1/workflows/{workflow_id}/versions",
        json!({
            "get": operation("listWorkflowVersions", "List workflow versions", "workflow", true, None, Some(array_ref("WorkflowVersionInfo"))),
            "post": operation("createWorkflowVersion", "Create a workflow definition version", "workflow", true, Some(json_ref("CreateWorkflowVersionRequest")), Some(json_ref("WorkflowDefinitionRecord"))),
        }),
    );
    add(
        "/api/v1/workflows/{workflow_id}/versions/{version}/activate",
        json!({
            "post": operation("activateWorkflowVersion", "Activate a workflow version for future runs", "workflow", true, None, Some(json_ref("WorkflowVersionInfo"))),
        }),
    );

    // Workflow runs
    add(
        "/api/v1/workflows/{workflow_id}/runs",
        json!({
            "post": operation("startWorkflowRun", "Start a workflow run", "workflow", true, Some(json_ref("StartWorkflowRunRequest")), Some(json_ref("StartRunResponse"))),
        }),
    );
    add(
        "/api/v1/workflows/runs",
        json!({
            "get": operation("listWorkflowRuns", "List workflow runs", "workflow", true, None, Some(array_ref("WorkflowRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}",
        json!({
            "get": operation("getWorkflowRun", "Get workflow run", "workflow", true, None, Some(json_ref("WorkflowRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/nodes",
        json!({
            "get": operation("listWorkflowNodeRuns", "List node runs", "workflow", true, None, Some(array_ref("WorkflowNodeRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/checkpoint",
        json!({
            "get": operation("getWorkflowCheckpoint", "Get latest run checkpoint", "workflow", true, None, Some(json_ref("WorkflowCheckpoint"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/cancel",
        json!({
            "post": operation("cancelWorkflowRun", "Cancel a workflow run", "workflow", true, None, Some(json_ref("WorkflowRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/resume",
        json!({
            "post": operation("resumeWorkflowRun", "Resume a paused workflow run", "workflow", true, Some(json_ref("ResumeWorkflowRunRequest")), Some(json_ref("WorkflowRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/replay",
        json!({
            "post": operation("replayWorkflowRun", "Replay a workflow run with its original input", "workflow", true, Some(json_ref("ReplayWorkflowRunRequest")), Some(json_ref("ReplayRunResponse"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/webhook",
        json!({
            "post": operation("deliverWorkflowWebhook", "Deliver an external event to a paused run", "workflow", true, Some(json_ref("WorkflowWebhookRequest")), Some(json_ref("WorkflowRun"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/events",
        json!({
            "get": operation("listWorkflowEvents", "List workflow run events after a sequence cursor", "workflow", true, None, Some(array_ref("WorkflowEvent"))),
        }),
    );
    add(
        "/api/v1/workflows/runs/{run_id}/events/stream",
        json!({
            "get": {
                "operationId": "streamWorkflowEvents",
                "summary": "Stream workflow run events (SSE)",
                "tags": ["workflow"],
                "security": security(true),
                "parameters": [
                    query_param("tenant_id", "string", "uuid", false),
                    query_param("after_seq", "integer", "int64", false),
                    query_param("limit", "integer", "int32", false),
                ],
                "responses": responses(None, &["text/event-stream"]),
            }
        }),
    );

    // Data sources
    add(
        "/api/v1/data-sources",
        json!({
            "get": operation("listDataSources", "List tenant data sources", "data-sources", true, None, Some(array_ref("DataSourceRecord"))),
            "post": operation("createDataSource", "Create a tenant data source", "data-sources", true, Some(json_ref("DataSourceRecord")), Some(json_ref("DataSourceRecord"))),
        }),
    );
    add(
        "/api/v1/data-sources/{id}",
        json!({
            "get": operation("getDataSource", "Get data source", "data-sources", true, None, Some(json_ref("DataSourceRecord"))),
            "put": operation("updateDataSource", "Update data source", "data-sources", true, Some(json_ref("DataSourceRecord")), Some(json_ref("DataSourceRecord"))),
            "delete": operation("deleteDataSource", "Delete data source", "data-sources", true, None, None),
        }),
    );
    add(
        "/api/v1/data-sources/{id}/query",
        json!({
            "post": operation("executeSql", "Execute a read or write SQL request", "data-sources", true, Some(json_ref("SqlRequest")), Some(json_ref("SqlResult"))),
        }),
    );
    add(
        "/api/v1/data-sources/{id}/query/batch",
        json!({
            "post": operation("executeSqlBatch", "Execute a SQL batch transactionally", "data-sources", true, Some(json_ref("SqlBatchRequest")), Some(array_ref("SqlResult"))),
        }),
    );
    add(
        "/api/v1/data-sources/{id}/schema",
        json!({
            "get": operation("introspectDataSource", "Introspect data source schema", "data-sources", true, None, Some(array_ref("TableInfo"))),
        }),
    );

    Value::Object(paths)
}

fn components() -> Value {
    json!({
        "securitySchemes": {
            "bearerAuth": {
                "type": "http",
                "scheme": "bearer",
                "description": "Enterprise API key in `Authorization: Bearer mofa_<prefix>_<secret>`."
            },
            "apiKeyAuth": {
                "type": "apiKey",
                "in": "header",
                "name": "x-api-key",
                "description": "Enterprise API key alternative header."
            }
        },
        "responses": {
            "BadRequest": error_response("Invalid request or validation failure"),
            "Unauthorized": error_response("Missing or invalid API key"),
            "Forbidden": error_response("Insufficient scope or tenant access"),
            "NotFound": error_response("Resource not found"),
            "Conflict": error_response("State or idempotency conflict"),
            "PaymentRequired": error_response("Insufficient credits"),
            "UnprocessableEntity": error_response("Query or pricing failed"),
            "InternalError": error_response("Internal storage or execution failure"),
            "NotConfigured": error_response("Feature is not configured on this gateway")
        },
        "schemas": schemas(),
    })
}

fn schemas() -> Value {
    json!({
        "OpenApiDocument": { "type": "object", "description": "OpenAPI 3.1 document" },
        "Error": {
            "type": "object",
            "properties": {
                "error": { "type": "string" },
                "code": { "type": "string" },
                "details": { "type": ["string", "null"] }
            },
            "required": ["error"]
        },
        "Tenant": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "name": { "type": "string" },
                "slug": { "type": "string" },
                "status": { "type": "string", "enum": ["active", "suspended"] },
                "billing_currency": { "type": "string", "enum": ["CNY", "USD"] },
                "billing_mode": { "type": "string", "enum": ["user_prepaid", "user_then_tenant", "tenant_pool"] }
            }
        },
        "CreateTenantRequest": {
            "type": "object",
            "properties": {
                "name": { "type": "string" },
                "slug": { "type": "string" },
                "billing_currency": { "type": "string", "enum": ["CNY", "USD"] },
                "billing_mode": { "type": "string" }
            },
            "required": ["name", "slug"]
        },
        "UpdateTenantRequest": { "type": "object" },
        "UserAccount": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "tenant_id": { "type": "string", "format": "uuid" },
                "email": { "type": "string", "format": "email" },
                "display_name": { "type": "string" },
                "role": { "type": "string", "enum": ["platform_admin", "tenant_admin", "member"] },
                "status": { "type": "string", "enum": ["active", "disabled"] }
            }
        },
        "CreateUserRequest": {
            "type": "object",
            "properties": {
                "email": { "type": "string", "format": "email" },
                "display_name": { "type": "string" },
                "role": { "type": "string" }
            },
            "required": ["email", "display_name"]
        },
        "UpdateUserRequest": { "type": "object" },
        "ApiKey": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "tenant_id": { "type": "string", "format": "uuid" },
                "user_id": { "type": ["string", "null"], "format": "uuid" },
                "name": { "type": "string" },
                "key_prefix": { "type": "string" },
                "scopes": { "type": "array", "items": { "type": "string" } },
                "status": { "type": "string", "enum": ["active", "revoked", "expired"] }
            }
        },
        "CreateApiKeyRequest": {
            "type": "object",
            "properties": {
                "user_id": { "type": ["string", "null"], "format": "uuid" },
                "name": { "type": "string" },
                "scopes": { "type": "array", "items": { "type": "string" } }
            },
            "required": ["name"]
        },
        "IssuedApiKeyResponse": {
            "type": "object",
            "properties": {
                "api_key": { "$ref": "#/components/schemas/ApiKey" },
                "plaintext_key": { "type": "string" }
            },
            "required": ["api_key", "plaintext_key"]
        },
        "AuditLog": {
            "type": "object",
            "properties": {
                "id": { "type": "integer", "format": "int64" },
                "tenant_id": { "type": ["string", "null"], "format": "uuid" },
                "actor_type": { "type": "string" },
                "actor_id": { "type": ["string", "null"], "format": "uuid" },
                "action": { "type": "string" },
                "resource_type": { "type": "string" },
                "resource_id": { "type": "string" },
                "detail": {},
                "created_at": { "type": "string", "format": "date-time" }
            }
        },
        "PriceRule": { "type": "object" },
        "CreatePriceRuleRequest": { "type": "object" },
        "CreditRate": { "type": "object" },
        "CreditAccount": { "type": "object" },
        "CreditTransaction": { "type": "object" },
        "CreditGrantRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": ["string", "null"], "format": "uuid" },
                "owner_type": { "type": ["string", "null"], "enum": ["tenant", "user", null] },
                "owner_id": { "type": ["string", "null"], "format": "uuid" },
                "user_id": { "type": ["string", "null"], "format": "uuid" },
                "amount_microcredits": { "type": "integer", "format": "int64" },
                "idempotency_key": { "type": "string" },
                "note": { "type": ["string", "null"] }
            },
            "required": ["amount_microcredits", "idempotency_key"]
        },
        "BudgetRule": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "tenant_id": { "type": "string", "format": "uuid" },
                "scope_type": { "type": "string", "enum": ["tenant", "user", "agent", "session"] },
                "scope_id": { "type": "string" },
                "period": { "type": "string", "enum": ["session", "daily", "monthly"] },
                "max_microcredits": { "type": ["integer", "null"], "format": "int64" },
                "max_tokens": { "type": ["integer", "null"], "format": "int64" },
                "enabled": { "type": "boolean" }
            }
        },
        "QuotaStatus": {
            "type": "object",
            "properties": {
                "rule_id": { "type": "string", "format": "uuid" },
                "scope_type": { "type": "string" },
                "scope_id": { "type": "string" },
                "period": { "type": "string" },
                "max_microcredits": { "type": ["integer", "null"] },
                "used_microcredits": { "type": "integer" },
                "remaining_microcredits": { "type": ["integer", "null"] },
                "microcredits_exceeded": { "type": "boolean" },
                "max_tokens": { "type": ["integer", "null"] },
                "used_tokens": { "type": "integer" },
                "remaining_tokens": { "type": ["integer", "null"] },
                "tokens_exceeded": { "type": "boolean" }
            }
        },
        "PlanQuotaStatus": {
            "type": "object",
            "properties": {
                "subscription_id": { "type": "string", "format": "uuid" },
                "plan_id": { "type": "string", "format": "uuid" },
                "plan_code": { "type": "string" },
                "plan_name": { "type": "string" },
                "included_microcredits": { "type": "integer" },
                "overage_allowed": { "type": "boolean" },
                "quota_limits": {},
                "current_period_start": { "type": "string", "format": "date-time" },
                "current_period_end": { "type": "string", "format": "date-time" }
            }
        },
        "QuotaSummary": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "generated_at": { "type": "string", "format": "date-time" },
                "usage": { "$ref": "#/components/schemas/UsageSummary" },
                "plan": { "anyOf": [{ "$ref": "#/components/schemas/PlanQuotaStatus" }, { "type": "null" }] },
                "quotas": { "type": "array", "items": { "$ref": "#/components/schemas/QuotaStatus" } }
            }
        },
        "QuotaCheckRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "user_id": { "type": "string", "format": "uuid" },
                "agent_id": { "type": "string" },
                "session_id": { "type": "string" },
                "requested_microcredits": { "type": "integer", "format": "int64" },
                "requested_tokens": { "type": "integer", "format": "int64", "minimum": 0 }
            }
        },
        "QuotaCheckResponse": {
            "type": "object",
            "properties": { "allowed": { "type": "boolean" } },
            "required": ["allowed"]
        },
        "UsageRecord": { "type": "object" },
        "UsageSummary": {
            "type": "object",
            "properties": {
                "total_calls": { "type": "integer", "format": "int64" },
                "success_calls": { "type": "integer", "format": "int64" },
                "failed_calls": { "type": "integer", "format": "int64" },
                "prompt_tokens": { "type": "integer", "format": "int64" },
                "completion_tokens": { "type": "integer", "format": "int64" },
                "total_tokens": { "type": "integer", "format": "int64" },
                "total_microcredits": { "type": "integer", "format": "int64" }
            }
        },
        "UsageReport": {
            "type": "object",
            "properties": {
                "group_by": { "type": "string" },
                "summary": { "$ref": "#/components/schemas/UsageSummary" },
                "groups": { "type": "array", "items": { "type": "object" } }
            }
        },
        "Plan": { "type": "object" },
        "Subscription": { "type": "object" },
        "BillingStatement": { "type": "object" },
        "InvoiceLine": { "type": "object" },
        "CreditPackage": { "type": "object" },
        "RechargeOrder": { "type": "object" },
        "RechargeOrderResponse": { "type": "object" },
        "PaymentChannelSetting": { "type": "object" },
        "WebhookOutcome": { "type": "object" },
        "WorkflowDefinitionRecord": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "workflow_id": { "type": "string" },
                "version": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "definition": { "type": "object" },
                "created_at": { "type": "string", "format": "date-time" },
                "updated_at": { "type": "string", "format": "date-time" }
            }
        },
        "WorkflowVersionInfo": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "workflow_id": { "type": "string" },
                "version": { "type": "string" },
                "name": { "type": "string" },
                "description": { "type": "string" },
                "active": { "type": "boolean" },
                "created_at": { "type": "string", "format": "date-time" },
                "updated_at": { "type": "string", "format": "date-time" }
            }
        },
        "CreateWorkflowVersionRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "version": { "type": "string" },
                "definition": {}
            },
            "required": ["version", "definition"]
        },
        "StartWorkflowRunRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "input": {},
                "version": { "type": ["string", "null"] },
                "idempotency_key": { "type": ["string", "null"] },
                "wait": { "type": "boolean", "default": true }
            }
        },
        "StartRunResponse": {
            "type": "object",
            "properties": {
                "run": { "$ref": "#/components/schemas/WorkflowRun" },
                "replayed": { "type": "boolean" }
            },
            "required": ["run", "replayed"]
        },
        "ResumeWorkflowRunRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "node_id": { "type": ["string", "null"] },
                "input": {}
            }
        },
        "ReplayWorkflowRunRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "version": { "type": ["string", "null"] },
                "idempotency_key": { "type": ["string", "null"] },
                "wait": { "type": "boolean", "default": true }
            }
        },
        "ReplayRunResponse": {
            "type": "object",
            "properties": {
                "source_run_id": { "type": "string", "format": "uuid" },
                "run": { "$ref": "#/components/schemas/WorkflowRun" },
                "replayed": { "type": "boolean" }
            }
        },
        "WorkflowWebhookRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "event_type": { "type": ["string", "null"] },
                "input": {}
            }
        },
        "WorkflowRun": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "tenant_id": { "type": "string", "format": "uuid" },
                "workflow_id": { "type": "string" },
                "workflow_version": { "type": "string" },
                "status": { "type": "string", "enum": ["pending", "running", "paused", "completed", "failed", "cancelled"] },
                "input": {},
                "output": {},
                "current_node_id": { "type": ["string", "null"] },
                "error": { "type": ["string", "null"] },
                "idempotency_key": { "type": ["string", "null"] },
                "created_by": { "type": ["string", "null"], "format": "uuid" },
                "created_at": { "type": "string", "format": "date-time" },
                "started_at": { "type": ["string", "null"], "format": "date-time" },
                "completed_at": { "type": ["string", "null"], "format": "date-time" },
                "updated_at": { "type": "string", "format": "date-time" }
            }
        },
        "WorkflowNodeRun": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "run_id": { "type": "string", "format": "uuid" },
                "node_id": { "type": "string" },
                "node_type": { "type": "string" },
                "status": { "type": "string", "enum": ["running", "completed", "failed", "waiting", "cancelled", "skipped"] },
                "attempt": { "type": "integer" },
                "input": {},
                "output": {},
                "error": { "type": ["string", "null"] },
                "started_at": { "type": "string", "format": "date-time" },
                "completed_at": { "type": ["string", "null"], "format": "date-time" },
                "updated_at": { "type": "string", "format": "date-time" }
            }
        },
        "WorkflowCheckpoint": {
            "type": "object",
            "properties": {
                "run_id": { "type": "string", "format": "uuid" },
                "state": { "type": "object" },
                "next_node_id": { "type": ["string", "null"] },
                "waiting_node_id": { "type": ["string", "null"] },
                "updated_at": { "type": "string", "format": "date-time" }
            }
        },
        "WorkflowEvent": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "run_id": { "type": "string", "format": "uuid" },
                "seq": { "type": "integer", "format": "int64" },
                "event_type": { "type": "string" },
                "node_id": { "type": ["string", "null"] },
                "payload": {},
                "created_at": { "type": "string", "format": "date-time" }
            }
        },
        "DataSourceRecord": {
            "type": "object",
            "properties": {
                "id": { "type": "string", "format": "uuid" },
                "tenant_id": { "type": "string", "format": "uuid" },
                "name": { "type": "string" },
                "kind": { "type": "string" },
                "host": { "type": "string" },
                "port": { "type": "integer" },
                "database": { "type": "string" },
                "username": { "type": "string" },
                "credential_ref": { "type": "string" },
                "allow_write": { "type": "boolean" },
                "enabled": { "type": "boolean" }
            }
        },
        "SqlRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "query": { "type": "string" },
                "params": { "type": "array", "items": {} },
                "mode": { "type": "string", "enum": ["read", "write"], "default": "read" },
                "max_rows": { "type": ["integer", "null"] },
                "timeout_ms": { "type": ["integer", "null"] },
                "idempotency_key": { "type": ["string", "null"] }
            },
            "required": ["query"]
        },
        "SqlBatchRequest": {
            "type": "object",
            "properties": {
                "tenant_id": { "type": "string", "format": "uuid" },
                "statements": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "params": { "type": "array", "items": {} }
                        },
                        "required": ["query"]
                    }
                },
                "mode": { "type": "string", "enum": ["read", "write"] },
                "transactional": { "type": "boolean", "default": true },
                "timeout_ms": { "type": ["integer", "null"] }
            },
            "required": ["statements"]
        },
        "SqlResult": {
            "type": "object",
            "properties": {
                "columns": { "type": "array", "items": { "type": "string" } },
                "rows": { "type": "array", "items": { "type": "object" } },
                "row_count": { "type": "integer", "format": "int64" },
                "affected_rows": { "type": ["integer", "null"], "format": "int64" },
                "replayed": { "type": "boolean" }
            }
        },
        "TableInfo": { "type": "object" }
    })
}

fn security(required: bool) -> Value {
    if required {
        json!([{ "bearerAuth": [] }, { "apiKeyAuth": [] }])
    } else {
        json!([])
    }
}

fn operation(
    operation_id: &str,
    summary: &str,
    tag: &str,
    authenticated: bool,
    request_body: Option<Value>,
    success: Option<Value>,
) -> Value {
    let mut value = json!({
        "operationId": operation_id,
        "summary": summary,
        "tags": [tag],
        "security": security(authenticated),
        "parameters": [
            query_param("tenant_id", "string", "uuid", false)
        ],
        "responses": responses(success, &["application/json"]),
    });
    if let Some(schema) = request_body {
        value["requestBody"] = json!({
            "required": true,
            "content": {
                "application/json": { "schema": schema },
                "application/yaml": { "schema": { "type": "string" } },
                "application/toml": { "schema": { "type": "string" } },
                "text/yaml": { "schema": { "type": "string" } }
            }
        });
    }
    value
}

fn operation_unauthenticated(
    operation_id: &str,
    summary: &str,
    tag: &str,
    request_body: Option<Value>,
    success: Option<Value>,
) -> Value {
    operation(operation_id, summary, tag, false, request_body, success)
}

fn query_param(name: &str, kind: &str, format: &str, required: bool) -> Value {
    let mut param = json!({
        "name": name,
        "in": "query",
        "required": required,
        "schema": { "type": kind }
    });
    if !format.is_empty() {
        param["schema"]["format"] = json!(format);
    }
    param
}

fn json_ref(name: &str) -> Value {
    json!({ "$ref": format!("#/components/schemas/{name}") })
}

fn array_ref(name: &str) -> Value {
    json!({
        "type": "array",
        "items": { "$ref": format!("#/components/schemas/{name}") }
    })
}

fn responses(success: Option<Value>, content_types: &[&str]) -> Value {
    let mut success_content = serde_json::Map::new();
    for content_type in content_types {
        success_content.insert(
            (*content_type).to_string(),
            json!({ "schema": success.clone().unwrap_or_else(|| json!({})) }),
        );
    }
    json!({
        "200": {
            "description": "Success",
            "content": success_content
        },
        "400": { "$ref": "#/components/responses/BadRequest" },
        "401": { "$ref": "#/components/responses/Unauthorized" },
        "403": { "$ref": "#/components/responses/Forbidden" },
        "404": { "$ref": "#/components/responses/NotFound" },
        "409": { "$ref": "#/components/responses/Conflict" },
        "422": { "$ref": "#/components/responses/UnprocessableEntity" },
        "500": { "$ref": "#/components/responses/InternalError" },
        "501": { "$ref": "#/components/responses/NotConfigured" }
    })
}

fn error_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": {
            "application/json": {
                "schema": { "$ref": "#/components/schemas/Error" }
            }
        }
    })
}

/// `GET /api/v1/openapi.json` handler.
pub async fn openapi_json() -> Json<Value> {
    Json(openapi_document())
}

/// Router exposing the OpenAPI document.
pub fn openapi_router() -> Router {
    Router::new()
        .route("/api/v1/openapi.json", get(openapi_json))
        .route("/openapi.json", get(openapi_json))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_is_deterministic_and_covers_core_surfaces() {
        let first = openapi_document();
        let second = openapi_document();
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
        assert_eq!(first["openapi"], "3.1.0");
        let paths = first["paths"].as_object().unwrap();
        for path in [
            "/api/v1/quotas",
            "/api/v1/admin/credits/grant",
            "/api/v1/admin/credits/adjust",
            "/api/v1/workflows/{workflow_id}/versions",
            "/api/v1/workflows/runs/{run_id}/replay",
            "/api/v1/data-sources/{id}/query",
            "/api/v1/admin/audit-logs",
        ] {
            assert!(paths.contains_key(path), "missing path {path}");
        }
        assert!(first["components"]["securitySchemes"]["bearerAuth"].is_object());
        assert!(first["components"]["schemas"]["WorkflowRun"].is_object());
    }
}
