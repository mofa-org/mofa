//! Durable workflow runtime and tenant data source HTTP API.
//!
//! All routes are authenticated with an enterprise API key and scoped by the
//! key's tenant. Admin capabilities are granted by the `admin`, `*` or the
//! resource-specific scopes (`workflow:read`, `workflow:write`,
//! `workflow:run`, `data:read`, `data:write`).

use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use bytes::Bytes;
use chrono::Utc;
use futures::stream::{self, Stream};
use mofa_foundation::data::PostgresDataSourceService;
use mofa_foundation::workflow::{
    NodeDefinition, ReplayRunOptions, ResumeRunOptions, StartRunOptions, WorkflowDefinition,
    WorkflowEvent, WorkflowRuntime, parse_definition_document,
};
use mofa_kernel::data::{
    DataSourceKind, DataSourceRecord, SqlBatchRequest, SqlExecutor, SqlMode, SqlRequest,
    SqlStatement,
};
use mofa_kernel::enterprise::{EnterpriseError, TenantContext};
use mofa_kernel::workflow::{WorkflowRunStatus, WorkflowRuntimeError};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::GatewayError;
use crate::handlers::enterprise::{audit, authenticate, resolve_tenant};
use crate::state::AppState;

type ApiResult<T> = Result<T, GatewayError>;

fn workflow_runtime(state: &AppState) -> ApiResult<&Arc<WorkflowRuntime>> {
    state
        .workflow
        .as_ref()
        .ok_or(GatewayError::NotConfigured("workflow runtime"))
}

fn data_service(state: &AppState) -> ApiResult<&Arc<PostgresDataSourceService>> {
    state
        .data_sources
        .as_ref()
        .ok_or(GatewayError::NotConfigured("data source service"))
}

fn has_scope(ctx: &TenantContext, required: &[&str]) -> bool {
    ctx.is_platform_admin
        || ctx.scopes.iter().any(|scope| {
            let scope = scope.as_str();
            scope == "*" || scope == "admin" || required.contains(&scope)
        })
}

fn require_scope(ctx: &TenantContext, required: &[&str]) -> ApiResult<()> {
    if has_scope(ctx, required) {
        Ok(())
    } else {
        Err(EnterpriseError::Forbidden(format!("scope {} required", required.join(" or "))).into())
    }
}

fn invalid(message: impl Into<String>) -> GatewayError {
    WorkflowRuntimeError::InvalidInput(message.into()).into()
}

/// Append a workflow audit record when enterprise services are configured.
async fn audit_workflow(
    state: &AppState,
    tenant_id: Uuid,
    ctx: &TenantContext,
    action: &str,
    resource_type: &str,
    resource_id: impl Into<String>,
    detail: Option<Value>,
) {
    if let Some(services) = &state.enterprise {
        audit(
            services,
            Some(tenant_id),
            ctx,
            action,
            resource_type,
            resource_id,
            detail,
        )
        .await;
    }
}

/// Decode a workflow definition document from a raw HTTP body.
fn decode_definition_body(body: &[u8], format: Option<&str>) -> ApiResult<WorkflowDefinition> {
    let body_text = std::str::from_utf8(body)
        .map_err(|e| invalid(format!("definition body must be UTF-8: {e}")))?;
    let normalized = format.map(|value| value.trim().to_ascii_lowercase());
    let definition: WorkflowDefinition = if matches!(normalized.as_deref(), Some("json")) {
        let value: Value = serde_json::from_str(body_text)
            .map_err(|e| invalid(format!("invalid JSON body: {e}")))?;
        match value.get("definition") {
            Some(Value::String(inner)) => parse_definition_document(inner, None)?,
            Some(inner) => serde_json::from_value(inner.clone())
                .map_err(|e| invalid(format!("invalid workflow definition: {e}")))?,
            None => serde_json::from_value(value)
                .map_err(|e| invalid(format!("invalid workflow definition: {e}")))?,
        }
    } else {
        parse_definition_document(body_text, normalized.as_deref())?
    };
    mofa_foundation::workflow::WorkflowDslParser::validate(&definition)
        .map_err(|e| invalid(e.to_string()))?;
    Ok(definition)
}

// ─────────────────────────────────────────────────────────────────────────────
// Workflow definitions
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct TenantQuery {
    tenant_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
struct DefinitionQuery {
    tenant_id: Option<Uuid>,
    version: Option<String>,
    format: Option<String>,
}

/// POST /api/v1/workflows/definitions
async fn save_definition(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<DefinitionQuery>,
    body: Bytes,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    if tenant.is_nil() {
        return Err(invalid("a tenant-scoped API key is required"));
    }

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let format = query.format.clone().or_else(|| {
        if content_type.contains("yaml") || content_type.contains("yml") {
            Some("yaml".to_string())
        } else if content_type.contains("toml") {
            Some("toml".to_string())
        } else if content_type.contains("json") {
            Some("json".to_string())
        } else {
            None
        }
    });
    let definition = decode_definition_body(&body, format.as_deref())?;
    let record = runtime.save_definition(tenant, &definition).await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.definition.save",
        "workflow_definition",
        format!("{}@{}", record.workflow_id, record.version),
        Some(json!({ "name": record.name, "version": record.version })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(record)))
}

/// GET /api/v1/workflows/definitions
async fn list_definitions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(runtime.list_definitions(tenant).await?))
}

/// GET /api/v1/workflows/definitions/:workflow_id
async fn get_definition(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workflow_id): Path<String>,
    Query(query): Query<DefinitionQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(
        runtime
            .get_definition(tenant, &workflow_id, query.version.as_deref())
            .await?,
    ))
}

/// GET /api/v1/workflows/:workflow_id/versions
async fn list_versions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workflow_id): Path<String>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(runtime.list_versions(tenant, &workflow_id).await?))
}

#[derive(Debug, Deserialize)]
struct CreateVersionRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    version: String,
    definition: Value,
}

/// POST /api/v1/workflows/:workflow_id/versions
///
/// Saves a new (or replacement) version of an existing workflow. The body can
/// embed either a workflow definition object or a YAML/TOML/JSON document
/// string. The path's workflow ID must match `metadata.id`.
async fn create_version(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workflow_id): Path<String>,
    Json(req): Json<CreateVersionRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    if tenant.is_nil() {
        return Err(invalid("a tenant-scoped API key is required"));
    }
    let version = req.version.trim();
    if version.is_empty() {
        return Err(invalid("version must not be empty"));
    }
    let mut definition: WorkflowDefinition = match req.definition {
        Value::String(document) => parse_definition_document(&document, None)?,
        value => serde_json::from_value(value)
            .map_err(|e| invalid(format!("invalid workflow definition: {e}")))?,
    };
    if definition.metadata.id != workflow_id {
        return Err(invalid(format!(
            "definition metadata.id '{}' does not match path workflow '{}'",
            definition.metadata.id, workflow_id
        )));
    }
    definition.metadata.version = Some(version.to_string());
    mofa_foundation::workflow::WorkflowDslParser::validate(&definition)
        .map_err(|e| invalid(e.to_string()))?;
    let record = runtime.save_definition(tenant, &definition).await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.version.create",
        "workflow_definition",
        format!("{workflow_id}@{version}"),
        Some(json!({ "name": record.name })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(record)))
}

/// POST /api/v1/workflows/:workflow_id/versions/:version/activate
async fn activate_version(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((workflow_id, version)): Path<(String, String)>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    let summary = runtime
        .activate_version(tenant, &workflow_id, &version)
        .await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.version.activate",
        "workflow_definition",
        format!("{workflow_id}@{version}"),
        None,
    )
    .await;
    Ok(Json(summary))
}

// ─────────────────────────────────────────────────────────────────────────────
// Workflow runs
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct StartRunRequest {
    #[serde(default)]
    input: Value,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default = "default_true")]
    wait: bool,
    #[serde(default)]
    tenant_id: Option<Uuid>,
}

fn default_true() -> bool {
    true
}

/// POST /api/v1/workflows/:workflow_id/runs
async fn start_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(workflow_id): Path<String>,
    Json(req): Json<StartRunRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:run", "workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    let header_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let result = runtime
        .start_run(StartRunOptions {
            tenant_id: tenant,
            workflow_id,
            version: req.version,
            input: req.input,
            idempotency_key: req
                .idempotency_key
                .filter(|k| !k.trim().is_empty())
                .or(header_key),
            created_by: ctx.user_id,
            wait: req.wait,
        })
        .await?;
    let status = if result.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.run.start",
        "workflow_run",
        result.run.id.to_string(),
        Some(json!({
            "workflow_id": result.run.workflow_id,
            "version": result.run.workflow_version,
            "replayed": result.replayed,
        })),
    )
    .await;
    Ok((
        status,
        Json(json!({ "run": result.run, "replayed": result.replayed })),
    ))
}

#[derive(Debug, Deserialize)]
struct ListRunsQuery {
    tenant_id: Option<Uuid>,
    workflow_id: Option<String>,
    status: Option<String>,
    limit: Option<i64>,
}

/// GET /api/v1/workflows/runs
async fn list_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<ListRunsQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    let status = match query.status.as_deref() {
        Some(value) if !value.trim().is_empty() => {
            Some(WorkflowRunStatus::parse(value.trim()).map_err(|e| invalid(e.to_string()))?)
        }
        _ => None,
    };
    let limit = query.limit.unwrap_or(100).clamp(1, 500);
    Ok(Json(
        runtime
            .list_runs(tenant, query.workflow_id.as_deref(), status, limit)
            .await?,
    ))
}

/// GET /api/v1/workflows/runs/:run_id
async fn get_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(runtime.get_run(tenant, run_id).await?))
}

/// GET /api/v1/workflows/runs/:run_id/nodes
async fn list_node_runs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(runtime.list_node_runs(tenant, run_id).await?))
}

/// GET /api/v1/workflows/runs/:run_id/checkpoint
async fn get_checkpoint(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    let checkpoint = runtime.get_checkpoint(tenant, run_id).await?;
    match checkpoint {
        Some(checkpoint) => Ok(Json(checkpoint).into_response()),
        None => Err(WorkflowRuntimeError::NotFound(format!("checkpoint for run {run_id}")).into()),
    }
}

/// POST /api/v1/workflows/runs/:run_id/cancel
async fn cancel_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:run", "workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    let run = runtime.cancel_run(tenant, run_id).await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.run.cancel",
        "workflow_run",
        run_id.to_string(),
        None,
    )
    .await;
    Ok(Json(run))
}

#[derive(Debug, Deserialize)]
struct ResumeRequest {
    #[serde(default)]
    input: Value,
    #[serde(default)]
    node_id: Option<String>,
    #[serde(default)]
    tenant_id: Option<Uuid>,
}

/// POST /api/v1/workflows/runs/:run_id/resume
async fn resume_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Json(req): Json<ResumeRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:run", "workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    let run = runtime
        .resume_run(ResumeRunOptions {
            tenant_id: tenant,
            run_id,
            node_id: req.node_id,
            input: req.input,
        })
        .await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.run.resume",
        "workflow_run",
        run_id.to_string(),
        None,
    )
    .await;
    Ok(Json(run))
}

#[derive(Debug, Deserialize)]
struct ReplayRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    idempotency_key: Option<String>,
    #[serde(default = "default_true")]
    wait: bool,
}

/// POST /api/v1/workflows/runs/:run_id/replay
///
/// Starts a new run with the source run's input and definition version (or an
/// explicitly supplied version). The source run remains immutable.
async fn replay_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Json(req): Json<ReplayRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:run", "workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    let header_key = headers
        .get("idempotency-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let result = runtime
        .replay_run(ReplayRunOptions {
            tenant_id: tenant,
            run_id,
            version: req.version,
            idempotency_key: req
                .idempotency_key
                .filter(|key| !key.trim().is_empty())
                .or(header_key),
            created_by: ctx.user_id,
            wait: req.wait,
        })
        .await?;
    let status = if result.replayed {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.run.replay",
        "workflow_run",
        run_id.to_string(),
        Some(json!({
            "new_run_id": result.run.id,
            "version": result.run.workflow_version,
            "replayed": result.replayed,
        })),
    )
    .await;
    Ok((
        status,
        Json(json!({
            "source_run_id": result.source_run_id,
            "run": result.run,
            "replayed": result.replayed,
        })),
    ))
}

#[derive(Debug, Deserialize)]
struct WebhookRequest {
    #[serde(default)]
    event_type: Option<String>,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    tenant_id: Option<Uuid>,
}

/// POST /api/v1/workflows/runs/:run_id/webhook
///
/// Delivers an external event to the node a paused run is waiting on. The
/// configured wait node's `event_type` must match the supplied event type.
async fn workflow_webhook(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Json(req): Json<WebhookRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:run", "workflow:write", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    let run = runtime.get_run(tenant, run_id).await?;
    if run.status != WorkflowRunStatus::Paused {
        return Err(WorkflowRuntimeError::Conflict(format!(
            "run {} is not paused (status {})",
            run.id,
            run.status.as_str()
        ))
        .into());
    }
    let checkpoint = runtime
        .get_checkpoint(tenant, run_id)
        .await?
        .ok_or_else(|| WorkflowRuntimeError::Conflict("run has no checkpoint".to_string()))?;
    let waiting = checkpoint
        .waiting_node_id
        .ok_or_else(|| WorkflowRuntimeError::Conflict("run has no waiting node".to_string()))?;
    let record = runtime
        .get_definition(tenant, &run.workflow_id, Some(&run.workflow_version))
        .await?;
    let definition: WorkflowDefinition = serde_json::from_value(record.definition)
        .map_err(|e| WorkflowRuntimeError::Storage(format!("invalid stored definition: {e}")))?;
    let expected_event = definition.nodes.iter().find_map(|node| {
        if node.id() == waiting {
            match node {
                NodeDefinition::Wait { event_type, .. } => Some(event_type.clone()),
                _ => None,
            }
        } else {
            None
        }
    });
    if let Some(expected) = expected_event.as_deref() {
        if let Some(supplied) = req.event_type.as_deref()
            && supplied != expected
        {
            return Err(invalid(format!(
                "event_type '{supplied}' does not match waiting node event '{expected}'"
            )));
        }
    } else {
        return Err(invalid(format!(
            "waiting node '{waiting}' is not a wait node"
        )));
    }
    let resumed = runtime
        .resume_run(ResumeRunOptions {
            tenant_id: tenant,
            run_id,
            node_id: Some(waiting.clone()),
            input: req.input,
        })
        .await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "workflow.run.webhook",
        "workflow_run",
        run_id.to_string(),
        Some(json!({ "node_id": waiting, "event_type": req.event_type })),
    )
    .await;
    Ok(Json(resumed))
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    tenant_id: Option<Uuid>,
    after_seq: Option<i64>,
    limit: Option<i64>,
}

/// GET /api/v1/workflows/runs/:run_id/events
async fn list_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<EventsQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 1000);
    Ok(Json(
        runtime
            .list_events(tenant, run_id, query.after_seq.unwrap_or(0), limit)
            .await?,
    ))
}

struct SseState {
    runtime: Arc<WorkflowRuntime>,
    tenant_id: Uuid,
    run_id: Uuid,
    cursor: i64,
    pending: VecDeque<WorkflowEvent>,
    idle_polls: u32,
}

/// GET /api/v1/workflows/runs/:run_id/events/stream
async fn stream_events(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(run_id): Path<Uuid>,
    Query(query): Query<EventsQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["workflow:read", "workflow:admin"])?;
    let runtime = workflow_runtime(&state)?.clone();
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    // Ensure the run exists in the caller's tenant before opening the stream.
    runtime.get_run(tenant, run_id).await?;
    let cursor = query
        .after_seq
        .or_else(|| {
            headers
                .get("last-event-id")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse::<i64>().ok())
        })
        .unwrap_or(0);
    let initial_limit = query.limit.unwrap_or(200).clamp(1, 1000);
    let initial = runtime
        .list_events(tenant, run_id, cursor, initial_limit)
        .await?;
    let sse_state = SseState {
        runtime,
        tenant_id: tenant,
        run_id,
        cursor,
        pending: initial.into_iter().collect(),
        idle_polls: 0,
    };
    let event_stream = stream::unfold(sse_state, |mut st| async move {
        loop {
            if let Some(event) = st.pending.pop_front() {
                st.cursor = event.seq;
                let wire = Event::default()
                    .id(event.seq.to_string())
                    .event(event.event_type.clone())
                    .json_data(&event.payload)
                    .unwrap_or_else(|_| {
                        Event::default()
                            .id(event.seq.to_string())
                            .event(event.event_type)
                            .data("{}")
                    });
                return Some((Ok::<Event, Infallible>(wire), st));
            }
            match st
                .runtime
                .list_events(st.tenant_id, st.run_id, st.cursor, 200)
                .await
            {
                Ok(events) if !events.is_empty() => {
                    st.idle_polls = 0;
                    st.pending.extend(events);
                    continue;
                }
                Ok(_) => {}
                Err(_) => return None,
            }
            match st.runtime.get_run(st.tenant_id, st.run_id).await {
                Ok(run) if run.status.is_terminal() => return None,
                Ok(_) => {}
                Err(_) => return None,
            }
            st.idle_polls += 1;
            if st.idle_polls > 300 {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    });
    let stream: std::pin::Pin<Box<dyn Stream<Item = Result<Event, Infallible>> + Send>> =
        Box::pin(event_stream);
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

// ─────────────────────────────────────────────────────────────────────────────
// Data sources
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct CreateDataSourceRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    name: String,
    #[serde(default)]
    kind: DataSourceKind,
    host: String,
    #[serde(default)]
    port: Option<u16>,
    database: String,
    username: String,
    credential_ref: String,
    #[serde(default)]
    ssl_mode: Option<String>,
    #[serde(default)]
    max_connections: Option<u32>,
    #[serde(default)]
    statement_timeout_ms: Option<u64>,
    #[serde(default)]
    max_rows: Option<u32>,
    #[serde(default)]
    allow_write: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// POST /api/v1/data-sources
async fn create_data_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateDataSourceRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:write", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    if tenant.is_nil() {
        return Err(invalid("a tenant-scoped API key is required"));
    }
    let now = Utc::now();
    let record = DataSourceRecord {
        id: Uuid::now_v7(),
        tenant_id: tenant,
        name: req.name,
        kind: req.kind,
        host: req.host,
        port: req.port.unwrap_or(5432),
        database: req.database,
        username: req.username,
        credential_ref: req.credential_ref,
        ssl_mode: req.ssl_mode,
        max_connections: req.max_connections.unwrap_or(5),
        statement_timeout_ms: req.statement_timeout_ms.unwrap_or(30_000),
        max_rows: req.max_rows.unwrap_or(1000),
        allow_write: req.allow_write.unwrap_or(false),
        enabled: req.enabled.unwrap_or(true),
        created_at: now,
        updated_at: now,
    };
    let record = svc.create_data_source(record).await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "data_source.create",
        "data_source",
        record.id.to_string(),
        Some(json!({ "name": record.name, "kind": record.kind })),
    )
    .await;
    Ok((StatusCode::CREATED, Json(record)))
}

/// GET /api/v1/data-sources
async fn list_data_sources(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:read", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(svc.list_data_sources(tenant).await?))
}

/// GET /api/v1/data-sources/:id
async fn get_data_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:read", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(svc.get_data_source(tenant, id).await?))
}

#[derive(Debug, Deserialize)]
struct UpdateDataSourceRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    kind: Option<DataSourceKind>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    database: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    credential_ref: Option<String>,
    #[serde(default)]
    ssl_mode: Option<String>,
    #[serde(default)]
    max_connections: Option<u32>,
    #[serde(default)]
    statement_timeout_ms: Option<u64>,
    #[serde(default)]
    max_rows: Option<u32>,
    #[serde(default)]
    allow_write: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
}

/// PUT /api/v1/data-sources/:id
async fn update_data_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateDataSourceRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:write", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    let mut record = svc.get_data_source(tenant, id).await?;
    if let Some(value) = req.name {
        record.name = value;
    }
    if let Some(value) = req.kind {
        record.kind = value;
    }
    if let Some(value) = req.host {
        record.host = value;
    }
    if let Some(value) = req.port {
        record.port = value;
    }
    if let Some(value) = req.database {
        record.database = value;
    }
    if let Some(value) = req.username {
        record.username = value;
    }
    if let Some(value) = req.credential_ref {
        record.credential_ref = value;
    }
    if let Some(value) = req.ssl_mode {
        record.ssl_mode = Some(value);
    }
    if let Some(value) = req.max_connections {
        record.max_connections = value;
    }
    if let Some(value) = req.statement_timeout_ms {
        record.statement_timeout_ms = value;
    }
    if let Some(value) = req.max_rows {
        record.max_rows = value;
    }
    if let Some(value) = req.allow_write {
        record.allow_write = value;
    }
    if let Some(value) = req.enabled {
        record.enabled = value;
    }
    let record = svc.update_data_source(record).await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "data_source.update",
        "data_source",
        id.to_string(),
        None,
    )
    .await;
    Ok(Json(record))
}

/// DELETE /api/v1/data-sources/:id
async fn delete_data_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:write", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    if !svc.delete_data_source(tenant, id).await? {
        return Err(mofa_kernel::data::DataError::NotFound(format!("data source {id}")).into());
    }
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "data_source.delete",
        "data_source",
        id.to_string(),
        None,
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
struct ExecuteSqlRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    query: String,
    #[serde(default)]
    params: Vec<Value>,
    #[serde(default)]
    mode: SqlMode,
    #[serde(default)]
    max_rows: Option<u32>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    idempotency_key: Option<String>,
}

/// POST /api/v1/data-sources/:id/query
async fn execute_sql(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ExecuteSqlRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:read", "data:write", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    if req.mode == SqlMode::Write {
        require_scope(&ctx, &["data:write", "data:admin"])?;
    }
    let header_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string);
    let result = svc
        .execute(SqlRequest {
            tenant_id: tenant,
            data_source_id: id,
            statement: SqlStatement {
                query: req.query,
                params: req.params,
            },
            mode: req.mode,
            max_rows: req.max_rows,
            timeout_ms: req.timeout_ms,
            idempotency_key: req
                .idempotency_key
                .filter(|k| !k.trim().is_empty())
                .or(header_key),
        })
        .await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "data_source.query",
        "data_source",
        id.to_string(),
        Some(json!({ "mode": req.mode, "rows": result.rows.len() })),
    )
    .await;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct ExecuteBatchRequest {
    #[serde(default)]
    tenant_id: Option<Uuid>,
    statements: Vec<SqlStatement>,
    #[serde(default)]
    mode: SqlMode,
    #[serde(default = "default_true")]
    transactional: bool,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

/// POST /api/v1/data-sources/:id/query/batch
async fn execute_sql_batch(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Json(req): Json<ExecuteBatchRequest>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:read", "data:write", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, req.tenant_id)?;
    if req.mode == SqlMode::Write {
        require_scope(&ctx, &["data:write", "data:admin"])?;
    }
    let statements = req.statements.len();
    let results = svc
        .execute_batch(SqlBatchRequest {
            tenant_id: tenant,
            data_source_id: id,
            statements: req.statements,
            mode: req.mode,
            transactional: req.transactional,
            timeout_ms: req.timeout_ms,
        })
        .await?;
    audit_workflow(
        &state,
        tenant,
        &ctx,
        "data_source.query.batch",
        "data_source",
        id.to_string(),
        Some(json!({
            "mode": req.mode,
            "statements": statements,
            "transactional": req.transactional,
        })),
    )
    .await;
    Ok(Json(results))
}

/// GET /api/v1/data-sources/:id/schema
async fn introspect_data_source(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(id): Path<Uuid>,
    Query(query): Query<TenantQuery>,
) -> ApiResult<impl IntoResponse> {
    let ctx = authenticate(&state, &headers).await?;
    require_scope(&ctx, &["data:read", "data:admin"])?;
    let svc = data_service(&state)?;
    let tenant = resolve_tenant(&ctx, query.tenant_id)?;
    Ok(Json(svc.introspect_schema(tenant, id).await?))
}

// ─────────────────────────────────────────────────────────────────────────────
// Router
// ─────────────────────────────────────────────────────────────────────────────

/// Build the durable workflow runtime and data source API router.
pub fn workflow_router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/api/v1/workflows/definitions",
            get(list_definitions).post(save_definition),
        )
        .route(
            "/api/v1/workflows/definitions/:workflow_id",
            get(get_definition),
        )
        .route(
            "/api/v1/workflows/:workflow_id/versions",
            get(list_versions).post(create_version),
        )
        .route(
            "/api/v1/workflows/:workflow_id/versions/:version/activate",
            post(activate_version),
        )
        .route("/api/v1/workflows/runs", get(list_runs))
        .route("/api/v1/workflows/:workflow_id/runs", post(start_run))
        .route("/api/v1/workflows/runs/:run_id", get(get_run))
        .route("/api/v1/workflows/runs/:run_id/nodes", get(list_node_runs))
        .route(
            "/api/v1/workflows/runs/:run_id/checkpoint",
            get(get_checkpoint),
        )
        .route("/api/v1/workflows/runs/:run_id/cancel", post(cancel_run))
        .route("/api/v1/workflows/runs/:run_id/resume", post(resume_run))
        .route("/api/v1/workflows/runs/:run_id/replay", post(replay_run))
        .route(
            "/api/v1/workflows/runs/:run_id/webhook",
            post(workflow_webhook),
        )
        .route("/api/v1/workflows/runs/:run_id/events", get(list_events))
        .route(
            "/api/v1/workflows/runs/:run_id/events/stream",
            get(stream_events),
        )
        .route(
            "/api/v1/data-sources",
            get(list_data_sources).post(create_data_source),
        )
        .route(
            "/api/v1/data-sources/:id",
            get(get_data_source)
                .put(update_data_source)
                .delete(delete_data_source),
        )
        .route("/api/v1/data-sources/:id/query", post(execute_sql))
        .route(
            "/api/v1/data-sources/:id/query/batch",
            post(execute_sql_batch),
        )
        .route(
            "/api/v1/data-sources/:id/schema",
            get(introspect_data_source),
        )
}
