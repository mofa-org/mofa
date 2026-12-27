//! Axum request handlers for the MoFA OpenAI-compatible inference gateway.
//!
//! Implements:
//! - `POST /v1/chat/completions` — non-streaming and SSE-streaming responses
//! - `GET  /v1/models`           — lists available models
//!
//! # Response headers
//!
//! Every response carries two extra headers:
//! - `X-MoFA-Backend`: where the request was actually routed (e.g., `local(qwen3)`)
//! - `X-MoFA-Latency-Ms`: end-to-end orchestrator latency in milliseconds

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;
use tokio::sync::RwLock;

use axum::Json;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::streaming::SseBuilder;

use mofa_foundation::inference::orchestrator::InferenceOrchestrator;
use mofa_foundation::inference::types::{InferenceRequest, RoutedBackend};

use super::rate_limiter::TokenBucketLimiter;
use super::types::{
    ChatCompletionRequest, ChatCompletionResponse, ChatMessage, Choice, GatewayErrorBody,
    ModelListResponse, ModelObject, Usage,
};

// ──────────────────────────────────────────────────────────────────────────────
// Shared application state
// ──────────────────────────────────────────────────────────────────────────────

/// Shared state injected into all axum handlers via `State<AppState>`.
#[derive(Clone)]
pub struct AppState {
    /// The inference orchestrator, protected for concurrent handler access.
    ///
    /// Uses `RwLock` so that read-only paths (e.g., `list_models`) do not
    /// contend with inference requests.
    pub orchestrator: Arc<RwLock<InferenceOrchestrator>>,
    /// Per-IP token-bucket rate limiter.
    pub limiter: Arc<Mutex<TokenBucketLimiter>>,
    /// Models advertised on the `/v1/models` endpoint.
    pub available_models: Vec<String>,
    /// Optional static API key for authentication.
    pub api_key: Option<String>,
    /// Optional enterprise billing services. When present, API keys are
    /// authenticated against the enterprise identity store and every call is
    /// priced, budget-checked, held and settled against credits.
    #[cfg(feature = "enterprise")]
    pub enterprise: Option<Arc<mofa_foundation::enterprise::EnterpriseServices>>,
}

// ──────────────────────────────────────────────────────────────────────────────
// Helpers
// ──────────────────────────────────────────────────────────────────────────────

/// Generate a pseudo-unique completion ID from the current timestamp.
fn completion_id() -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    format!("chatcmpl-mofa{ts}")
}

/// Current Unix timestamp in seconds.
fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build the two MoFA-specific response headers.
fn mofa_headers(backend: &str, latency_ms: u64) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(backend) {
        headers.insert("x-mofa-backend", v);
    }
    if let Ok(v) = HeaderValue::from_str(&latency_ms.to_string()) {
        headers.insert("x-mofa-latency-ms", v);
    }
    headers
}

/// Estimate a rough token count (approx 4 chars per token).
///
/// Uses integer arithmetic to avoid f32 precision loss on strings
/// longer than ~16 MB (2^24 bytes, the f32 mantissa limit).
pub(crate) fn estimate_tokens(s: &str) -> u32 {
    // (len + 3) / 4 is the ceiling-division equivalent of (len as f32 / 4.0).ceil()
    u32::try_from((s.len() + 3) / 4).unwrap_or(u32::MAX)
}

// ──────────────────────────────────────────────────────────────────────────────
// Rate-limit helper
// ──────────────────────────────────────────────────────────────────────────────

/// Check the rate limiter for `client_ip`.
///
/// Returns `None` if the request is allowed, or a `429` `Response` if the
/// bucket for this IP is exhausted.
async fn check_rate_limit(
    limiter: &Arc<Mutex<TokenBucketLimiter>>,
    client_ip: IpAddr,
) -> Option<Response> {
    let allowed = {
        let mut l = limiter.lock().await;
        l.check_and_consume(client_ip)
    };

    if allowed {
        None
    } else {
        let body = GatewayErrorBody::rate_limited();
        let response = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
        Some(response)
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Enterprise authentication & metering (feature = "enterprise")
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(feature = "enterprise")]
pub(crate) mod billing {
    use super::*;
    use mofa_kernel::enterprise::EnterpriseError;

    pub(crate) use mofa_foundation::enterprise::metering::{
        CallMeter, MeteredStream, estimate_completion_tokens,
        estimate_tokens as shared_estimate_tokens, infer_provider,
    };

    /// Extract an API key from `Authorization: Bearer` or `X-API-Key`.
    pub(crate) fn extract_api_key(headers: &HeaderMap) -> Option<String> {
        if let Some(auth) = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
        {
            if let Some(token) = auth
                .strip_prefix("Bearer ")
                .or_else(|| auth.strip_prefix("bearer "))
            {
                let token = token.trim();
                if !token.is_empty() {
                    return Some(token.to_string());
                }
            }
        }
        headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned)
    }

    /// Map an enterprise error to an OpenAI-style error response.
    pub(crate) fn error_response(err: EnterpriseError) -> Response {
        let (status, kind) = match &err {
            EnterpriseError::Unauthorized(_) => (StatusCode::UNAUTHORIZED, "authentication_error"),
            EnterpriseError::Forbidden(_) => (StatusCode::FORBIDDEN, "permission_error"),
            EnterpriseError::InsufficientCredits { .. } => {
                (StatusCode::PAYMENT_REQUIRED, "insufficient_credits")
            }
            EnterpriseError::BudgetExceeded(_) => (StatusCode::FORBIDDEN, "budget_exceeded"),
            EnterpriseError::PriceNotFound { .. } => {
                (StatusCode::UNPROCESSABLE_ENTITY, "price_not_found")
            }
            EnterpriseError::InvalidInput(_) => (StatusCode::BAD_REQUEST, "invalid_request_error"),
            EnterpriseError::IdempotencyConflict(_) | EnterpriseError::AlreadyExists(_) => {
                (StatusCode::CONFLICT, "conflict_error")
            }
            _ => (StatusCode::INTERNAL_SERVER_ERROR, "server_error"),
        };
        let body = GatewayErrorBody::new(err.to_string(), kind);
        (status, Json(body)).into_response()
    }

    /// Build the metering wrapper for a token stream when enterprise services
    /// and an authenticated tenant context are present.
    pub(crate) fn wrap_stream(
        stream: mofa_kernel::llm::streaming::BoxTokenStream,
        meter: Option<CallMeter>,
    ) -> mofa_kernel::llm::streaming::BoxTokenStream {
        mofa_foundation::enterprise::metering::wrap_stream(stream, meter)
    }

    #[allow(dead_code)]
    pub(crate) fn shared_token_estimate(value: &str) -> u32 {
        shared_estimate_tokens(value)
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// GET /v1/models
// ──────────────────────────────────────────────────────────────────────────────

/// Handler for `GET /v1/models`.
pub async fn list_models(State(state): State<AppState>) -> impl IntoResponse {
    let data: Vec<ModelObject> = state
        .available_models
        .iter()
        .map(|id| ModelObject {
            id: id.clone(),
            object: "model".to_string(),
            created: unix_now(),
            owned_by: "mofa".to_string(),
        })
        .collect();

    Json(ModelListResponse {
        object: "list".to_string(),
        data,
    })
}

// ──────────────────────────────────────────────────────────────────────────────
// POST /v1/chat/completions
// ──────────────────────────────────────────────────────────────────────────────

/// Handler for `POST /v1/chat/completions`.
///
/// Routes the request through the `InferenceOrchestrator` and returns either a
/// full JSON response or a Server-Sent Event stream depending on `stream`.
pub async fn chat_completions(
    State(state): State<AppState>,
    headers_map: HeaderMap,
    ConnectInfo(addr): ConnectInfo<std::net::SocketAddr>,
    Json(req): Json<ChatCompletionRequest>,
) -> Response {
    // ── Authentication ────────────────────────────────────────────────────────
    #[cfg(feature = "enterprise")]
    let mut enterprise_tenant = None;
    #[cfg(feature = "enterprise")]
    let mut enterprise_services = None;

    #[cfg(feature = "enterprise")]
    if let Some(services) = &state.enterprise {
        let Some(raw_key) = billing::extract_api_key(&headers_map) else {
            let err = GatewayErrorBody::new(
                "Missing API key (Authorization: Bearer or X-API-Key)",
                "authentication_error",
            );
            return (StatusCode::UNAUTHORIZED, Json(err)).into_response();
        };
        match services.identity.authenticate(&raw_key).await {
            Ok(ctx) => {
                enterprise_tenant = Some(ctx);
                enterprise_services = Some(services.clone());
            }
            Err(err) => return billing::error_response(err),
        }
    }

    #[cfg(feature = "enterprise")]
    let enterprise_configured = state.enterprise.is_some();
    #[cfg(not(feature = "enterprise"))]
    let enterprise_configured = false;

    if !enterprise_configured && let Some(expected_key) = &state.api_key {
        let auth_header = headers_map
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("");

        let provided_key = auth_header.strip_prefix("Bearer ").unwrap_or("").trim();

        // Constant-time comparison via `subtle` to prevent timing side-channel attacks.
        // Pad both values to equal length so no information is leaked about key length.
        use subtle::ConstantTimeEq;
        let max_len = provided_key.len().max(expected_key.len());
        let mut a = vec![0u8; max_len];
        let mut b = vec![0u8; max_len];
        a[..provided_key.len()].copy_from_slice(provided_key.as_bytes());
        b[..expected_key.len()].copy_from_slice(expected_key.as_bytes());
        let len_ok = (provided_key.len() == expected_key.len()) as u8;
        let keys_match = a.ct_eq(&b).unwrap_u8() & len_ok;

        if keys_match != 1 {
            let err = GatewayErrorBody::new("Invalid API key provided", "authentication_error");
            return (StatusCode::UNAUTHORIZED, Json(err)).into_response();
        }
    }

    // ── Rate limit ────────────────────────────────────────────────────────────
    if let Some(denied) = check_rate_limit(&state.limiter, addr.ip()).await {
        return denied;
    }

    // ── Validate ──────────────────────────────────────────────────────────────
    if req.messages.is_empty() {
        let err = GatewayErrorBody::invalid_request("messages must not be empty");
        return (StatusCode::BAD_REQUEST, Json(err)).into_response();
    }

    // ── Build InferenceRequest ────────────────────────────────────────────────
    let prompt = req.to_prompt();
    let inference_req =
        InferenceRequest::new(&req.model, &prompt, 7168).with_priority(req.priority());

    // ── Enterprise price/budget check and credit hold ─────────────────────────
    #[cfg(feature = "enterprise")]
    let mut meter = match (enterprise_services.as_ref(), enterprise_tenant.as_ref()) {
        (Some(services), Some(tenant)) => {
            let prompt_tokens = estimate_tokens(&prompt);
            let max_completion_tokens = req.max_tokens.unwrap_or(4096);
            match billing::CallMeter::start(
                services.clone(),
                tenant.tenant_id,
                tenant.user_id,
                &req.model,
                prompt_tokens,
                max_completion_tokens,
            )
            .await
            {
                Ok(meter) => Some(meter),
                Err(err) => return billing::error_response(err),
            }
        }
        _ => None,
    };
    #[cfg(not(feature = "enterprise"))]
    let mut meter: Option<()> = None;
    let _ = &meter;

    // ── Invoke orchestrator ───────────────────────────────────────────────────
    let start = Instant::now();
    if req.stream {
        let (result, token_stream) = {
            let mut orch = state.orchestrator.write().await;
            orch.infer_stream(&inference_req)
        };
        let latency_ms = start.elapsed().as_millis() as u64;

        let backend_label = result.routed_to.to_string();
        let model_used = req.model.clone();
        let headers = mofa_headers(&backend_label, latency_ms);

        if let RoutedBackend::Rejected { reason } = result.routed_to {
            #[cfg(feature = "enterprise")]
            if let Some(meter) = meter.take() {
                let _ = meter
                    .fail(
                        mofa_kernel::enterprise::UsageStatus::Failed,
                        format!("backend rejected: {reason}"),
                    )
                    .await;
            }
            return build_rejected_response(reason, headers);
        }

        #[cfg(feature = "enterprise")]
        let token_stream = billing::wrap_stream(token_stream, meter.take());
        build_streaming_response(token_stream, model_used, headers)
    } else {
        let result = {
            let mut orch = state.orchestrator.write().await;
            orch.infer(&inference_req)
        };
        let latency_ms = start.elapsed().as_millis() as u64;

        let backend_label = result.routed_to.to_string();
        let output_text = result.output.clone();
        let model_used = req.model.clone();
        let headers = mofa_headers(&backend_label, latency_ms);

        if let RoutedBackend::Rejected { reason } = result.routed_to {
            #[cfg(feature = "enterprise")]
            if let Some(meter) = meter.take() {
                let _ = meter
                    .fail(
                        mofa_kernel::enterprise::UsageStatus::Failed,
                        format!("backend rejected: {reason}"),
                    )
                    .await;
            }
            return build_rejected_response(reason, headers);
        }

        let completion_tokens = estimate_tokens(&output_text);
        #[cfg(feature = "enterprise")]
        if let Some(meter) = meter.take()
            && let Err(err) = meter.settle(completion_tokens).await
        {
            return billing::error_response(err);
        }
        let _ = completion_tokens;
        build_nstream_response(output_text, model_used, prompt, headers)
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Non-streaming response builder
// ──────────────────────────────────────────────────────────────────────────────

fn build_nstream_response(
    output: String,
    model: String,
    prompt: String,
    headers: HeaderMap,
) -> Response {
    let prompt_tokens = estimate_tokens(&prompt);
    let completion_tokens = estimate_tokens(&output);

    let resp = ChatCompletionResponse {
        id: completion_id(),
        object: "chat.completion".to_string(),
        created: unix_now(),
        model,
        choices: vec![Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".to_string(),
                content: output,
            },
            finish_reason: "stop".to_string(),
        }],
        usage: Usage {
            prompt_tokens,
            completion_tokens,
            total_tokens: prompt_tokens + completion_tokens,
        },
    };

    let mut response = Json(resp).into_response();
    response.headers_mut().extend(headers);
    response
}

fn build_rejected_response(reason: String, headers: HeaderMap) -> Response {
    let err = GatewayErrorBody::server_error(reason);
    let mut response = (StatusCode::SERVICE_UNAVAILABLE, Json(err)).into_response();
    response.headers_mut().extend(headers);
    response
}

// ──────────────────────────────────────────────────────────────────────────────
// SSE streaming response builder
// ──────────────────────────────────────────────────────────────────────────────

/// Build an SSE streaming response from the orchestrator's [`BoxTokenStream`].
///
/// Delegates to [`SseBuilder`] which handles the full OpenAI SSE event sequence:
/// role chunk → content chunks → stop chunk → `[DONE]`.
fn build_streaming_response(
    token_stream: mofa_kernel::llm::streaming::BoxTokenStream,
    model: String,
    headers: HeaderMap,
) -> Response {
    SseBuilder::new(model)
        .with_headers(headers)
        .build_response(token_stream)
}

// ──────────────────────────────────────────────────────────────────────────────
// Tests
// ──────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::openai_compat::rate_limiter::TokenBucketLimiter;
    use mofa_foundation::inference::RoutingPolicy;
    use mofa_foundation::inference::orchestrator::{InferenceOrchestrator, OrchestratorConfig};
    use std::net::{IpAddr, Ipv4Addr};

    fn make_state(rpm: u32) -> AppState {
        let config = OrchestratorConfig::default();
        let orchestrator = Arc::new(RwLock::new(InferenceOrchestrator::new(config)));
        let limiter = Arc::new(Mutex::new(TokenBucketLimiter::new(rpm)));
        AppState {
            orchestrator,
            limiter,
            available_models: vec!["mofa-local".to_string(), "gpt-4o".to_string()],
            api_key: None,
            #[cfg(feature = "enterprise")]
            enterprise: None,
        }
    }

    fn make_state_with_auth(rpm: u32, key: &str) -> AppState {
        let mut state = make_state(rpm);
        state.api_key = Some(key.to_string());
        state
    }

    fn make_rejecting_state(rpm: u32) -> AppState {
        let config = OrchestratorConfig {
            memory_capacity_mb: 100,
            routing_policy: RoutingPolicy::LocalOnly,
            ..OrchestratorConfig::default()
        };
        let orchestrator = Arc::new(RwLock::new(InferenceOrchestrator::new(config)));
        let limiter = Arc::new(Mutex::new(TokenBucketLimiter::new(rpm)));
        AppState {
            orchestrator,
            limiter,
            available_models: vec!["mofa-local".to_string()],
            api_key: None,
            #[cfg(feature = "enterprise")]
            enterprise: None,
        }
    }

    #[tokio::test]
    async fn test_check_rate_limit_allows_within_budget() {
        let state = make_state(5);
        let ip = IpAddr::V4(Ipv4Addr::new(1, 2, 3, 4));
        for _ in 0..5 {
            assert!(check_rate_limit(&state.limiter, ip).await.is_none());
        }
    }

    #[tokio::test]
    async fn test_check_rate_limit_rejects_over_budget() {
        let state = make_state(2);
        let ip = IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9));
        check_rate_limit(&state.limiter, ip).await;
        check_rate_limit(&state.limiter, ip).await;
        let result = check_rate_limit(&state.limiter, ip).await;
        assert!(result.is_some(), "3rd request should be denied at 2 RPM");
    }

    #[test]
    fn test_non_streaming_response_shape() {
        let resp = build_nstream_response(
            "I am a helpful AI.".to_string(),
            "mofa-local".to_string(),
            "user: hello".to_string(),
            HeaderMap::new(),
        );
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn test_mofa_headers_set_correctly() {
        let headers = mofa_headers("local(qwen3)", 42);
        assert!(headers.contains_key("x-mofa-backend"));
        assert!(headers.contains_key("x-mofa-latency-ms"));
        assert_eq!(
            headers.get("x-mofa-latency-ms").unwrap().to_str().unwrap(),
            "42"
        );
    }

    #[test]
    fn test_estimate_tokens() {
        assert!(estimate_tokens("Hello world") >= 2);
    }

    #[test]
    fn test_completion_id_unique() {
        let id1 = completion_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let id2 = completion_id();
        assert_ne!(id1, id2);
    }

    #[tokio::test]
    async fn test_streaming_response_ends_with_done() {
        use axum::body::to_bytes;
        use mofa_kernel::llm::streaming::{StreamChunk, StreamError};
        use mofa_kernel::llm::types::FinishReason;

        // Build a BoxTokenStream with one content chunk and a stop chunk.
        let chunks: Vec<Result<StreamChunk, StreamError>> = vec![
            Ok(StreamChunk::text("hi")),
            Ok(StreamChunk::done(FinishReason::Stop)),
        ];
        let token_stream: mofa_kernel::llm::streaming::BoxTokenStream =
            Box::pin(futures::stream::iter(chunks));

        let resp =
            build_streaming_response(token_stream, "test-model".to_string(), HeaderMap::new());

        // Collect SSE body and check that it ends with [DONE]
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        let data_lines: Vec<&str> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .collect();

        assert!(!data_lines.is_empty(), "Expected SSE events");
        assert_eq!(
            *data_lines.last().unwrap(),
            "[DONE]",
            "stream must end with [DONE]"
        );
    }

    #[tokio::test]
    async fn test_auth_failure_with_wrong_key() {
        let state = make_state_with_auth(10, "secret-key");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer wrong-key".parse().unwrap(),
        );

        let req = ChatCompletionRequest {
            model: "test".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            stream: false,
            priority: crate::openai_compat::types::RequestPriorityParam::Normal,
            max_tokens: None,
            temperature: None,
        };

        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
        let resp = chat_completions(State(state), headers, ConnectInfo(addr), Json(req)).await;

        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_auth_success() {
        let state = make_state_with_auth(10, "secret-key");
        let mut headers = HeaderMap::new();
        // Test with Bearer prefix
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer secret-key".parse().unwrap(),
        );

        let req = ChatCompletionRequest {
            model: "test".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "hi".to_string(),
            }],
            stream: false,
            priority: crate::openai_compat::types::RequestPriorityParam::Normal,
            max_tokens: None,
            temperature: None,
        };

        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
        let resp = chat_completions(State(state), headers, ConnectInfo(addr), Json(req)).await;

        // It should reach orchestrator error if we don't mock it, but NOT auth error
        assert_ne!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn test_non_streaming_rejected_request_returns_503() {
        let state = make_rejecting_state(10);
        let headers = HeaderMap::new();

        let req = ChatCompletionRequest {
            model: "mofa-local".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "trigger local reject".to_string(),
            }],
            stream: false,
            priority: crate::openai_compat::types::RequestPriorityParam::Normal,
            max_tokens: None,
            temperature: None,
        };

        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
        let resp = chat_completions(State(state), headers, ConnectInfo(addr), Json(req)).await;

        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let headers = resp.headers();
        assert!(headers.contains_key("x-mofa-backend"));
        assert!(headers.contains_key("x-mofa-latency-ms"));
    }

    #[tokio::test]
    async fn test_streaming_rejected_request_returns_503() {
        let state = make_rejecting_state(10);
        let headers = HeaderMap::new();

        let req = ChatCompletionRequest {
            model: "mofa-local".to_string(),
            messages: vec![ChatMessage {
                role: "user".to_string(),
                content: "trigger local reject".to_string(),
            }],
            stream: true,
            priority: crate::openai_compat::types::RequestPriorityParam::Normal,
            max_tokens: None,
            temperature: None,
        };

        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 8080));
        let resp = chat_completions(State(state), headers, ConnectInfo(addr), Json(req)).await;

        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let headers = resp.headers();
        assert!(headers.contains_key("x-mofa-backend"));
        assert!(headers.contains_key("x-mofa-latency-ms"));
    }
}
