//! Shared enterprise metering for LLM and gateway calls.
//!
//! Prices a call against the tenant's active price rule, enforces persistent
//! budgets, reserves the upper-bound cost as a credit hold and settles or
//! releases it once the call finishes. Both the gateway (OpenAI-compatible
//! HTTP/SSE/WebSocket endpoints) and the foundation LLM client/agent path use
//! this implementation so metering semantics stay identical.

use std::pin::Pin;
use std::task::{Context, Poll};

use futures::Stream;
use mofa_kernel::enterprise::{
    BudgetCheck, CreditCost, EnterpriseError, EnterpriseResult, ResolvedPrice, TokenSource,
    UsageRecord, UsageStatus,
};
use mofa_kernel::llm::streaming::{BoxTokenStream, StreamChunk, StreamError};
use uuid::Uuid;

use super::EnterpriseServices;
use crate::llm::provider::ChatStream;
use crate::llm::types::{
    ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse, LLMError, LLMResult,
};

/// Default maximum completion tokens reserved when a request omits
/// `max_tokens`.
pub const DEFAULT_MAX_COMPLETION_TOKENS: u32 = 4096;

/// Estimate a token count from a UTF-8 byte length (4 bytes per token, rounded
/// up).
pub fn estimate_completion_tokens(bytes: usize) -> u32 {
    u32::try_from(bytes.saturating_add(3) / 4).unwrap_or(u32::MAX)
}

/// Estimate a rough token count from a string (approx. 4 characters/token).
pub fn estimate_tokens(s: &str) -> u32 {
    u32::try_from((s.len() + 3) / 4).unwrap_or(u32::MAX)
}

/// Infer the provider name from a model identifier.
///
/// Mirrors the gateway routing conventions: Claude models map to Anthropic,
/// Gemini models to Gemini, local/open-weight models to Ollama and everything
/// else to OpenAI.
pub fn infer_provider(model: &str) -> &'static str {
    let lower = model.to_ascii_lowercase();
    if lower.contains("claude") {
        "anthropic"
    } else if lower.contains("gemini") {
        "gemini"
    } else if lower.contains("qwen")
        || lower.contains("llama")
        || lower.contains("ollama")
        || lower.contains("local")
    {
        "ollama"
    } else {
        "openai"
    }
}

fn message_content_bytes(content: Option<&crate::llm::types::MessageContent>) -> usize {
    use crate::llm::types::{ContentPart, MessageContent};
    match content {
        Some(MessageContent::Text(text)) => text.len(),
        Some(MessageContent::Parts(parts)) => parts.iter().fold(0usize, |bytes, part| {
            let part_bytes = match part {
                ContentPart::Text { text } => text.len(),
                ContentPart::Image { image_url } => image_url.url.len(),
                ContentPart::Audio { audio } => audio.data.len().saturating_add(audio.format.len()),
                ContentPart::Video { video } => video.data.len().saturating_add(video.format.len()),
            };
            bytes.saturating_add(part_bytes)
        }),
        None => 0,
    }
}

/// Estimate prompt tokens for an LLM chat completion request.
pub fn estimate_chat_request_prompt_tokens(request: &ChatCompletionRequest) -> u32 {
    let mut bytes = 0usize;
    for message in &request.messages {
        bytes = bytes.saturating_add(message_content_bytes(message.content.as_ref()));
        if let Some(name) = &message.name {
            bytes = bytes.saturating_add(name.len());
        }
        if let Some(tool_call_id) = &message.tool_call_id {
            bytes = bytes.saturating_add(tool_call_id.len());
        }
        if let Some(tool_calls) = &message.tool_calls {
            for call in tool_calls {
                bytes = bytes
                    .saturating_add(call.id.len())
                    .saturating_add(call.function.name.len())
                    .saturating_add(call.function.arguments.len());
            }
        }
    }
    if let Some(tools) = &request.tools {
        for tool in tools {
            if let Ok(encoded) = serde_json::to_vec(tool) {
                bytes = bytes.saturating_add(encoded.len());
            }
        }
    }
    estimate_completion_tokens(bytes)
}

/// Estimate completion tokens for an LLM chat completion response.
pub fn estimate_chat_response_completion_tokens(response: &ChatCompletionResponse) -> u32 {
    let mut bytes = 0usize;
    for choice in &response.choices {
        bytes = bytes.saturating_add(message_content_bytes(choice.message.content.as_ref()));
        if let Some(tool_calls) = &choice.message.tool_calls {
            for call in tool_calls {
                bytes = bytes
                    .saturating_add(call.id.len())
                    .saturating_add(call.function.name.len())
                    .saturating_add(call.function.arguments.len());
            }
        }
    }
    estimate_completion_tokens(bytes)
}

/// Map an enterprise billing error into an [`LLMError`].
pub fn enterprise_error_to_llm_error(err: EnterpriseError) -> LLMError {
    match err {
        EnterpriseError::InsufficientCredits { .. } | EnterpriseError::BudgetExceeded(_) => {
            LLMError::QuotaExceeded(err.to_string())
        }
        EnterpriseError::PriceNotFound { .. } => LLMError::ModelNotFound(err.to_string()),
        EnterpriseError::Unauthorized(_) => LLMError::AuthError(err.to_string()),
        EnterpriseError::InvalidInput(_) | EnterpriseError::Forbidden(_) => {
            LLMError::ConfigError(err.to_string())
        }
        EnterpriseError::NotFound(_) => LLMError::ModelNotFound(err.to_string()),
        EnterpriseError::AlreadyExists(_)
        | EnterpriseError::IdempotencyConflict(_)
        | EnterpriseError::Payment(_)
        | EnterpriseError::Storage(_) => LLMError::Other(err.to_string()),
        other => LLMError::Other(other.to_string()),
    }
}

/// Enterprise billing scope attached to an LLM client, request or agent.
///
/// The calling tenant and user can be supplied explicitly as UUIDs, or
/// resolved from a [`mofa_kernel::agent::components::governance::ToolContext`].
#[derive(Clone)]
pub struct EnterpriseBillingConfig {
    /// Enterprise services used to price, budget-check and settle the call.
    pub services: std::sync::Arc<EnterpriseServices>,
    /// Tenant billed for the call.
    pub tenant_id: Uuid,
    /// Optional end user billed for the call.
    pub user_id: Option<Uuid>,
    /// Optional agent ID recorded on usage records.
    pub agent_id: Option<String>,
    /// Optional session ID recorded on usage records.
    pub session_id: Option<String>,
}

impl EnterpriseBillingConfig {
    /// Create a billing scope for `tenant_id` (and optional `user_id`).
    pub fn new(
        services: std::sync::Arc<EnterpriseServices>,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
    ) -> Self {
        Self {
            services,
            tenant_id,
            user_id,
            agent_id: None,
            session_id: None,
        }
    }

    /// Record an agent ID on resulting usage records.
    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        self.agent_id = Some(agent_id.into());
        self
    }

    /// Record a session ID on resulting usage records.
    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = Some(session_id.into());
        self
    }

    /// Resolve a billing scope from a tool governance context.
    ///
    /// Returns `None` when the context has no valid tenant UUID.
    pub fn from_tool_context(
        services: std::sync::Arc<EnterpriseServices>,
        ctx: &mofa_kernel::agent::components::governance::ToolContext,
    ) -> Option<Self> {
        let tenant_id = ctx
            .tenant_id
            .as_deref()
            .and_then(|value| Uuid::parse_str(value.trim()).ok())?;
        let user_id = ctx
            .user_id
            .as_deref()
            .and_then(|value| Uuid::parse_str(value.trim()).ok());
        Some(Self {
            services,
            tenant_id,
            user_id,
            agent_id: ctx.agent_id.clone(),
            session_id: ctx.session_id.clone(),
        })
    }

    /// Apply tenant/user/agent/session values from `ctx` when present.
    pub fn apply_tool_context(
        &mut self,
        ctx: &mofa_kernel::agent::components::governance::ToolContext,
    ) {
        if let Some(tenant_id) = ctx
            .tenant_id
            .as_deref()
            .and_then(|value| Uuid::parse_str(value.trim()).ok())
        {
            self.tenant_id = tenant_id;
        }
        if let Some(user_id) = ctx
            .user_id
            .as_deref()
            .and_then(|value| Uuid::parse_str(value.trim()).ok())
        {
            self.user_id = Some(user_id);
        }
        if self.agent_id.is_none() {
            self.agent_id = ctx.agent_id.clone();
        }
        if self.session_id.is_none() {
            self.session_id = ctx.session_id.clone();
        }
    }

    /// Start a metered call using this billing scope.
    pub async fn start_meter(
        &self,
        model: &str,
        prompt_tokens: u32,
        max_completion_tokens: u32,
    ) -> EnterpriseResult<CallMeter> {
        CallMeter::start_scoped(
            self.services.clone(),
            self.tenant_id,
            self.user_id,
            self.agent_id.clone(),
            self.session_id.clone(),
            model,
            prompt_tokens,
            max_completion_tokens,
        )
        .await
    }
}

/// In-flight call reservation plus price snapshot used to settle usage.
pub struct CallMeter {
    services: std::sync::Arc<EnterpriseServices>,
    tenant_id: Uuid,
    user_id: Option<Uuid>,
    agent_id: Option<String>,
    session_id: Option<String>,
    request_id: String,
    provider: String,
    model: String,
    prompt_tokens: u32,
    resolved: ResolvedPrice,
    hold_id: Uuid,
}

impl CallMeter {
    /// Price the request, enforce budgets and reserve credits before the
    /// upstream call starts.
    pub async fn start(
        services: std::sync::Arc<EnterpriseServices>,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        model: &str,
        prompt_tokens: u32,
        max_completion_tokens: u32,
    ) -> EnterpriseResult<Self> {
        Self::start_scoped(
            services,
            tenant_id,
            user_id,
            None,
            None,
            model,
            prompt_tokens,
            max_completion_tokens,
        )
        .await
    }

    /// Like [`CallMeter::start`] but records agent/session metadata on the
    /// resulting usage record.
    #[allow(clippy::too_many_arguments)]
    pub async fn start_scoped(
        services: std::sync::Arc<EnterpriseServices>,
        tenant_id: Uuid,
        user_id: Option<Uuid>,
        agent_id: Option<String>,
        session_id: Option<String>,
        model: &str,
        prompt_tokens: u32,
        max_completion_tokens: u32,
    ) -> EnterpriseResult<Self> {
        let now = chrono::Utc::now();
        let provider = infer_provider(model);
        let resolved = services
            .pricing
            .resolve_price(tenant_id, provider, model, now)
            .await?;
        let hold_cost = resolved.estimate_hold(prompt_tokens, max_completion_tokens)?;
        let requested_microcredits = hold_cost.total_microcredits.as_micros();
        services
            .budgets
            .check_budget(&BudgetCheck {
                tenant_id,
                user_id,
                agent_id: agent_id.clone(),
                session_id: session_id.clone(),
                requested_microcredits,
                requested_tokens: u64::from(prompt_tokens) + u64::from(max_completion_tokens),
                now,
            })
            .await?;
        let request_id = format!("chatcmpl-{}", Uuid::now_v7());
        let hold = services
            .credits
            .place_hold(
                tenant_id,
                user_id,
                request_id.clone(),
                requested_microcredits,
                now + chrono::Duration::minutes(15),
            )
            .await?;
        Ok(Self {
            services,
            tenant_id,
            user_id,
            agent_id,
            session_id,
            request_id,
            provider: provider.to_string(),
            model: model.to_string(),
            prompt_tokens,
            resolved,
            hold_id: hold.id,
        })
    }

    /// Unique request identifier passed to the credit service.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Hold ID reserved for this call.
    pub fn hold_id(&self) -> Uuid {
        self.hold_id
    }

    fn usage(
        &self,
        completion_tokens: u32,
        status: UsageStatus,
        cost: CreditCost,
        error_message: Option<String>,
    ) -> UsageRecord {
        UsageRecord {
            id: Uuid::now_v7(),
            request_id: self.request_id.clone(),
            tenant_id: self.tenant_id,
            user_id: self.user_id,
            agent_id: self.agent_id.clone(),
            session_id: self.session_id.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            prompt_tokens: self.prompt_tokens,
            completion_tokens,
            cached_tokens: 0,
            reasoning_tokens: 0,
            total_tokens: self.prompt_tokens.saturating_add(completion_tokens),
            price_id: Some(self.resolved.price_id),
            currency: self.resolved.currency,
            credit_rate_snapshot: self.resolved.microcredits_per_fiat_unit,
            input_microcredits: cost.input_microcredits.as_micros(),
            output_microcredits: cost.output_microcredits.as_micros(),
            total_microcredits: cost.total_microcredits.as_micros(),
            token_source: TokenSource::Estimated,
            billing_status: mofa_kernel::enterprise::BillingStatus::Pending,
            status,
            error_message,
            hold_id: Some(self.hold_id),
            occurred_at: chrono::Utc::now(),
        }
    }

    /// Settle the hold against actual (estimated) usage.
    pub async fn settle(self, completion_tokens: u32) -> EnterpriseResult<()> {
        let cost = self
            .resolved
            .actual_cost(self.prompt_tokens, completion_tokens)?;
        let usage = self.usage(completion_tokens, UsageStatus::Success, cost, None);
        self.services
            .credits
            .settle(self.hold_id, cost.total_microcredits.as_micros(), usage)
            .await?;
        Ok(())
    }

    /// Release the hold without charging and record the failed call.
    pub async fn fail(
        self,
        status: UsageStatus,
        reason: impl Into<String>,
    ) -> EnterpriseResult<()> {
        let reason = reason.into();
        let zero = mofa_kernel::enterprise::money::calculate_credit_cost(0, 0, 0, 0, 0)
            .expect("zero token cost is always valid");
        let usage = self.usage(0, status, zero, Some(reason.clone()));
        self.services
            .credits
            .fail_call(Some(self.hold_id), usage, &reason)
            .await
    }
}

/// Wraps a provider-agnostic token stream so that the hold is settled when the
/// stream ends and released if the client disconnects or the upstream fails.
pub struct MeteredStream {
    inner: BoxTokenStream,
    meter: Option<CallMeter>,
    completion_bytes: usize,
}

impl MeteredStream {
    /// Wrap `inner` with a held meter.
    pub fn new(inner: BoxTokenStream, meter: CallMeter) -> Self {
        Self {
            inner,
            meter: Some(meter),
            completion_bytes: 0,
        }
    }

    fn finish(&mut self, status: UsageStatus, reason: Option<String>) {
        let Some(meter) = self.meter.take() else {
            return;
        };
        let completion_tokens = estimate_completion_tokens(self.completion_bytes);
        tokio::spawn(async move {
            let result = match status {
                UsageStatus::Success => meter.settle(completion_tokens).await,
                _ => {
                    meter
                        .fail(
                            status,
                            reason.unwrap_or_else(|| "stream failed".to_string()),
                        )
                        .await
                }
            };
            if let Err(err) = result {
                tracing::error!(error = %err, "enterprise metering finalize failed");
            }
        });
    }
}

impl Stream for MeteredStream {
    type Item = Result<StreamChunk, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                this.completion_bytes = this.completion_bytes.saturating_add(chunk.delta.len());
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.finish(UsageStatus::Failed, Some(err.to_string()));
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.finish(UsageStatus::Success, None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for MeteredStream {
    fn drop(&mut self) {
        if self.meter.is_some() {
            self.finish(
                UsageStatus::Cancelled,
                Some("client disconnected".to_string()),
            );
        }
    }
}

/// Build the metering wrapper for a token stream when a meter is present.
pub fn wrap_stream(stream: BoxTokenStream, meter: Option<CallMeter>) -> BoxTokenStream {
    match meter {
        Some(meter) => Box::pin(MeteredStream::new(stream, meter)),
        None => stream,
    }
}

/// Wraps an LLM chat chunk stream so that completion tokens are estimated from
/// `choices[].delta.content` bytes and the hold is settled on completion or
/// released on error/cancellation.
pub struct MeteredChatStream {
    inner: ChatStream,
    meter: Option<CallMeter>,
    completion_bytes: usize,
}

impl MeteredChatStream {
    /// Wrap `inner` with a held meter.
    pub fn new(inner: ChatStream, meter: CallMeter) -> Self {
        Self {
            inner,
            meter: Some(meter),
            completion_bytes: 0,
        }
    }

    fn finish(&mut self, status: UsageStatus, reason: Option<String>) {
        let Some(meter) = self.meter.take() else {
            return;
        };
        let completion_tokens = estimate_completion_tokens(self.completion_bytes);
        tokio::spawn(async move {
            let result = match status {
                UsageStatus::Success => meter.settle(completion_tokens).await,
                _ => {
                    meter
                        .fail(
                            status,
                            reason.unwrap_or_else(|| "stream failed".to_string()),
                        )
                        .await
                }
            };
            if let Err(err) = result {
                tracing::error!(error = %err, "enterprise LLM stream metering finalize failed");
            }
        });
    }
}

impl Stream for MeteredChatStream {
    type Item = LLMResult<ChatCompletionChunk>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                for choice in &chunk.choices {
                    if let Some(content) = &choice.delta.content {
                        this.completion_bytes = this.completion_bytes.saturating_add(content.len());
                    }
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => {
                this.finish(UsageStatus::Failed, Some(err.to_string()));
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                this.finish(UsageStatus::Success, None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for MeteredChatStream {
    fn drop(&mut self) {
        if self.meter.is_some() {
            self.finish(
                UsageStatus::Cancelled,
                Some("client disconnected".to_string()),
            );
        }
    }
}

/// Wrap a provider chat stream with enterprise metering when a meter exists.
pub fn wrap_chat_stream(stream: ChatStream, meter: Option<CallMeter>) -> ChatStream {
    match meter {
        Some(meter) => Box::pin(MeteredChatStream::new(stream, meter)),
        None => stream,
    }
}
