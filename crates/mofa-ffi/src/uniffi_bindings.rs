//! UniFFI bindings implementation
//!
//! This module provides implementations for the types defined in mofa.udl,
//! exposing core MoFA functionality across Python, Kotlin, Swift, and Java.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::runtime::Runtime;
use tokio::sync::RwLock;

// =============================================================================
// Error Types
// =============================================================================

/// MoFA error type for UniFFI.
///
/// Intentionally NOT `#[non_exhaustive]` — UniFFI generates exhaustive matches
/// across the FFI boundary and requires all variants to be known at compile time.
///
/// At the FFI boundary every `error_stack::Report<*>` from internal code is
/// downcast to the closest `MoFaError` category via [`From`] impls below.
#[derive(Debug, thiserror::Error)]
pub enum MoFaError {
    #[error("Configuration error: {0}")]
    ConfigError(String),
    #[error("Runtime error: {0}")]
    RuntimeError(String),
    #[error("LLM error: {0}")]
    LLMError(String),
    #[error("IO error: {0}")]
    IoError(String),
    #[error("Invalid argument: {0}")]
    InvalidArgument(String),
    #[error("Tool error: {0}")]
    ToolError(String),
    #[error("Session error: {0}")]
    SessionError(String),
}

/// Convenience result alias for UniFFI-exposed functions.
///
/// Always `Result<T, MoFaError>` — `error_stack::Report` cannot cross the FFI
/// boundary. Use the [`From`] impls below to convert internal reports here.
pub type MoFaResult<T> = Result<T, MoFaError>;

// ── FFI boundary conversions: Report<*> → MoFaError ───────────────────────────
//
// The full causal chain is preserved in the Display output of the Report,
// which is forwarded as the error string. No information is silently discarded.

impl From<error_stack::Report<mofa_kernel::error::KernelError>> for MoFaError {
    fn from(r: error_stack::Report<mofa_kernel::error::KernelError>) -> Self {
        MoFaError::RuntimeError(r.to_string())
    }
}

impl From<error_stack::Report<mofa_kernel::agent::AgentError>> for MoFaError {
    fn from(r: error_stack::Report<mofa_kernel::agent::AgentError>) -> Self {
        MoFaError::RuntimeError(r.to_string())
    }
}

impl From<error_stack::Report<mofa_kernel::agent::types::GlobalError>> for MoFaError {
    fn from(r: error_stack::Report<mofa_kernel::agent::types::GlobalError>) -> Self {
        MoFaError::RuntimeError(r.to_string())
    }
}

impl From<error_stack::Report<mofa_foundation::llm::LLMError>> for MoFaError {
    fn from(r: error_stack::Report<mofa_foundation::llm::LLMError>) -> Self {
        MoFaError::LLMError(r.to_string())
    }
}

// =============================================================================
// Agent Lifecycle Types
// =============================================================================

/// Agent status (FFI-safe version of AgentState, without associated data)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentStatus {
    Created,
    Initializing,
    Ready,
    Running,
    Executing,
    Paused,
    Interrupted,
    ShuttingDown,
    Shutdown,
    Failed,
    Destroyed,
    Error,
}

impl From<&mofa_kernel::agent::types::AgentState> for AgentStatus {
    fn from(state: &mofa_kernel::agent::types::AgentState) -> Self {
        use mofa_kernel::agent::types::AgentState;
        match state {
            AgentState::Created => AgentStatus::Created,
            AgentState::Initializing => AgentStatus::Initializing,
            AgentState::Ready => AgentStatus::Ready,
            AgentState::Running => AgentStatus::Running,
            AgentState::Executing => AgentStatus::Executing,
            AgentState::Paused => AgentStatus::Paused,
            AgentState::Interrupted => AgentStatus::Interrupted,
            AgentState::ShuttingDown => AgentStatus::ShuttingDown,
            AgentState::Shutdown => AgentStatus::Shutdown,
            AgentState::Failed => AgentStatus::Failed,
            AgentState::Destroyed => AgentStatus::Destroyed,
            AgentState::Error(_) => AgentStatus::Error,
            _ => AgentStatus::Error,
        }
    }
}

/// Token usage statistics
#[derive(Debug, Clone)]
pub struct TokenUsageInfo {
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
}

/// Tool usage record
#[derive(Debug, Clone)]
pub struct ToolUsageRecord {
    pub name: String,
    pub input_json: String,
    pub output_json: Option<String>,
    pub success: bool,
    pub error: Option<String>,
    pub duration_ms: u64,
}

/// Structured agent output
#[derive(Debug, Clone)]
pub struct AgentOutputInfo {
    pub content: String,
    pub content_type: String,
    pub tools_used: Vec<ToolUsageRecord>,
    pub duration_ms: u64,
    pub token_usage: Option<TokenUsageInfo>,
    pub metadata_json: String,
}

impl From<&mofa_kernel::agent::types::AgentOutput> for AgentOutputInfo {
    fn from(output: &mofa_kernel::agent::types::AgentOutput) -> Self {
        use mofa_kernel::agent::types::OutputContent;

        let (content, content_type) = match &output.content {
            OutputContent::Text(s) => (s.clone(), "text".to_string()),
            OutputContent::Texts(v) => (v.join("\n"), "texts".to_string()),
            OutputContent::Json(v) => (v.to_string(), "json".to_string()),
            OutputContent::Binary(_) => ("[binary]".to_string(), "binary".to_string()),
            OutputContent::Stream => ("[stream]".to_string(), "stream".to_string()),
            OutputContent::Error(e) => (e.clone(), "error".to_string()),
            OutputContent::Empty => (String::new(), "empty".to_string()),
            _ => ("".to_string(), "unknown".to_string()),
        };

        let tools_used = output
            .tools_used
            .iter()
            .map(|t| ToolUsageRecord {
                name: t.name.clone(),
                input_json: t.input.to_string(),
                output_json: t.output.as_ref().map(|v| v.to_string()),
                success: t.success,
                error: t.error.clone(),
                duration_ms: t.duration_ms,
            })
            .collect();

        let token_usage = output.token_usage.as_ref().map(|u| TokenUsageInfo {
            prompt_tokens: u.prompt_tokens,
            completion_tokens: u.completion_tokens,
            total_tokens: u.total_tokens,
        });

        let metadata_json =
            serde_json::to_string(&output.metadata).unwrap_or_else(|_| "{}".to_string());

        AgentOutputInfo {
            content,
            content_type,
            tools_used,
            duration_ms: output.duration_ms,
            token_usage,
            metadata_json,
        }
    }
}

// =============================================================================
// LLM Types (matching UDL definitions)
// =============================================================================

/// LLM provider type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LLMProviderType {
    OpenAI,
    Ollama,
    Azure,
    Compatible,
    Anthropic,
    Gemini,
}

/// Chat message role
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

/// LLM configuration
#[derive(Debug, Clone)]
pub struct LLMConfig {
    pub provider: LLMProviderType,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub deployment: Option<String>,
    pub temperature: Option<f32>,
    pub max_tokens: Option<u32>,
    pub system_prompt: Option<String>,
}

/// Chat message
#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

// =============================================================================
// Session Management Types
// =============================================================================

/// Session message info for FFI
#[derive(Debug, Clone)]
pub struct SessionMessageInfo {
    pub role: String,
    pub content: String,
    pub timestamp: String,
}

// =============================================================================
// Tool System Types
// =============================================================================

/// Tool description for listing
#[derive(Debug, Clone)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub parameters_schema_json: String,
}

/// FFI tool execution result
#[derive(Debug, Clone)]
pub struct FfiToolResult {
    pub success: bool,
    pub output_json: String,
    pub error: Option<String>,
}

/// Governance context carried across the FFI boundary for a tool call.
#[derive(Debug, Clone, Default)]
pub struct FfiToolContext {
    pub tenant_id: Option<String>,
    pub user_id: Option<String>,
    pub session_id: Option<String>,
    pub task_id: Option<String>,
    pub agent_id: Option<String>,
    pub run_id: Option<String>,
    pub node_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub permissions: Vec<String>,
    pub approval_status: Option<String>,
    pub idempotency_key: Option<String>,
    pub timeout_ms: Option<u64>,
    pub metadata_json: Option<String>,
}

impl FfiToolContext {
    /// Convert into the kernel governance context.
    fn into_tool_context(self) -> Result<mofa_kernel::agent::components::ToolContext, MoFaError> {
        use mofa_kernel::agent::components::{ToolApprovalStatus, ToolContext};

        let mut ctx = ToolContext::new();
        ctx.tenant_id = self.tenant_id;
        ctx.user_id = self.user_id;
        ctx.session_id = self.session_id;
        ctx.task_id = self.task_id;
        ctx.agent_id = self.agent_id;
        ctx.run_id = self.run_id;
        ctx.node_id = self.node_id;
        ctx.tool_call_id = self.tool_call_id;
        ctx.permissions = self.permissions;
        ctx.idempotency_key = self.idempotency_key;
        ctx.approval_status = match self
            .approval_status
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            None | Some("") | Some("not_required") | Some("none") => {
                ToolApprovalStatus::NotRequired
            }
            Some("pending") => ToolApprovalStatus::Pending,
            Some("approved") => ToolApprovalStatus::Approved,
            Some("rejected") => ToolApprovalStatus::Rejected,
            Some(other) => {
                return Err(MoFaError::InvalidArgument(format!(
                    "unsupported approval_status '{other}'"
                )));
            }
        };
        if let Some(timeout_ms) = self.timeout_ms {
            let millis = i64::try_from(timeout_ms).unwrap_or(i64::MAX);
            ctx.deadline =
                chrono::Utc::now().checked_add_signed(chrono::Duration::milliseconds(millis));
        }
        if let Some(metadata_json) = self.metadata_json.as_deref() {
            let value: serde_json::Value = serde_json::from_str(metadata_json)
                .map_err(|e| MoFaError::InvalidArgument(format!("Invalid metadata JSON: {e}")))?;
            let map: std::collections::HashMap<String, serde_json::Value> =
                serde_json::from_value(value).map_err(|e| {
                    MoFaError::InvalidArgument(format!("metadata_json must be a JSON object: {e}"))
                })?;
            ctx.metadata = map;
        }
        Ok(ctx)
    }
}

impl From<&mofa_kernel::agent::components::ToolContext> for FfiToolContext {
    fn from(ctx: &mofa_kernel::agent::components::ToolContext) -> Self {
        use mofa_kernel::agent::components::ToolApprovalStatus;

        let approval_status = match ctx.approval_status {
            ToolApprovalStatus::NotRequired => "not_required",
            ToolApprovalStatus::Pending => "pending",
            ToolApprovalStatus::Approved => "approved",
            ToolApprovalStatus::Rejected => "rejected",
            _ => "not_required",
        };
        let timeout_ms = ctx
            .remaining_time()
            .map(|remaining| u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
        let metadata_json = if ctx.metadata.is_empty() {
            None
        } else {
            serde_json::to_string(&ctx.metadata).ok()
        };
        Self {
            tenant_id: ctx.tenant_id.clone(),
            user_id: ctx.user_id.clone(),
            session_id: ctx.session_id.clone(),
            task_id: ctx.task_id.clone(),
            agent_id: ctx.agent_id.clone(),
            run_id: ctx.run_id.clone(),
            node_id: ctx.node_id.clone(),
            tool_call_id: ctx.tool_call_id.clone(),
            permissions: ctx.permissions.clone(),
            approval_status: Some(approval_status.to_string()),
            idempotency_key: ctx.idempotency_key.clone(),
            timeout_ms,
            metadata_json,
        }
    }
}

/// Callback interface for foreign-language tool implementations
pub trait FfiToolCallback: Send + Sync {
    fn name(&self) -> String;
    fn description(&self) -> String;
    fn parameters_schema_json(&self) -> String;
    fn execute(&self, arguments_json: String) -> FfiToolResult;
}

/// Callback interface for foreign-language tools that consume the governance
/// context propagated through [`ToolRegistry::execute_tool_with_context`].
pub trait FfiContextToolCallback: Send + Sync {
    fn name(&self) -> String;
    fn description(&self) -> String;
    fn parameters_schema_json(&self) -> String;
    fn execute_with_context(
        &self,
        arguments_json: String,
        context: FfiToolContext,
    ) -> FfiToolResult;
}

// =============================================================================
// Namespace functions
// =============================================================================

/// Get MoFA version
pub(crate) fn get_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Create a new LLM Agent Builder
pub(crate) fn new_llm_agent_builder() -> Result<std::sync::Arc<LLMAgentBuilder>, MoFaError> {
    LLMAgentBuilder::create()
}

// =============================================================================
// LLM Agent Implementation
// =============================================================================

/// LLM Agent - the main interface for LLM interactions
///
/// This is the primary interface exposed to Python, Kotlin, Swift, and Java.
pub struct LLMAgent {
    agent_id: String,
    name: String,
    inner: Arc<RwLock<mofa_foundation::llm::LLMAgent>>,
    _inner: std::marker::PhantomData<()>,
    runtime: Arc<Runtime>,
    _runtime: std::marker::PhantomData<()>,
}

impl LLMAgent {
    /// Create from configuration file (agent.yml)
    pub fn from_config_file(config_path: String) -> Result<Self, MoFaError> {
        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;

        let agent = mofa_foundation::llm::agent_from_config(&config_path)
            .map_err(|e| MoFaError::ConfigError(e.to_string()))?;

        let agent_id = agent.config().agent_id.clone();
        let name = agent.config().name.clone();

        Ok(Self {
            agent_id,
            name,
            inner: Arc::new(RwLock::new(agent)),
            _inner: std::marker::PhantomData,
            runtime: Arc::new(runtime),
            _runtime: std::marker::PhantomData,
        })
    }

    /// Create from configuration dictionary
    pub fn from_config(
        config: LLMConfig,
        agent_id: String,
        name: String,
    ) -> Result<Self, MoFaError> {
        use mofa_foundation::llm::{
            AnthropicConfig, AnthropicProvider, GeminiConfig, GeminiProvider, LLMAgentBuilder,
            OpenAIConfig, OpenAIProvider,
        };

        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;

        let mut builder = LLMAgentBuilder::new().with_id(&agent_id).with_name(&name);

        // Create provider based on config
        let provider: Arc<dyn mofa_foundation::llm::LLMProvider> = match config.provider {
            LLMProviderType::OpenAI => {
                let api_key = config
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                    .ok_or_else(|| MoFaError::ConfigError("OpenAI API key not set".to_string()))?;

                let mut oai_config = OpenAIConfig::new(api_key);
                if let Some(model) = config.model.clone() {
                    oai_config = oai_config.with_model(model);
                }
                if let Some(base_url) = config.base_url.clone() {
                    oai_config = oai_config.with_base_url(base_url);
                }
                if let Some(temp) = config.temperature {
                    oai_config = oai_config.with_temperature(temp);
                }
                if let Some(tokens) = config.max_tokens {
                    oai_config = oai_config.with_max_tokens(tokens);
                }
                Arc::new(OpenAIProvider::with_config(oai_config))
            }
            LLMProviderType::Ollama => {
                let model = config.model.clone().unwrap_or_else(|| "llama2".to_string());
                Arc::new(OpenAIProvider::ollama(model))
            }
            LLMProviderType::Azure => {
                let endpoint = config
                    .base_url
                    .clone()
                    .ok_or_else(|| MoFaError::ConfigError("Azure endpoint not set".to_string()))?;
                let api_key = config
                    .api_key
                    .clone()
                    .ok_or_else(|| MoFaError::ConfigError("Azure API key not set".to_string()))?;
                let deployment = config
                    .deployment
                    .clone()
                    .or(config.model.clone())
                    .ok_or_else(|| {
                        MoFaError::ConfigError("Azure deployment not set".to_string())
                    })?;
                Arc::new(OpenAIProvider::azure(endpoint, api_key, deployment))
            }
            LLMProviderType::Compatible => {
                let base_url = config
                    .base_url
                    .clone()
                    .ok_or_else(|| MoFaError::ConfigError("base_url not set".to_string()))?;
                let model = config
                    .model
                    .clone()
                    .unwrap_or_else(|| "default".to_string());
                Arc::new(OpenAIProvider::local(base_url, model))
            }
            LLMProviderType::Anthropic => {
                let api_key = config
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                    .ok_or_else(|| {
                        MoFaError::ConfigError("Anthropic API key not set".to_string())
                    })?;

                let mut a_cfg = AnthropicConfig::new(api_key);
                if let Some(model) = config.model.clone() {
                    a_cfg = a_cfg.with_model(model);
                }
                if let Some(base_url) = config.base_url.clone() {
                    a_cfg = a_cfg.with_base_url(base_url);
                }
                if let Some(temp) = config.temperature {
                    a_cfg = a_cfg.with_temperature(temp);
                }
                if let Some(tokens) = config.max_tokens {
                    a_cfg = a_cfg.with_max_tokens(tokens);
                }

                Arc::new(AnthropicProvider::with_config(a_cfg))
            }
            LLMProviderType::Gemini => {
                let api_key = config
                    .api_key
                    .clone()
                    .or_else(|| std::env::var("GEMINI_API_KEY").ok())
                    .ok_or_else(|| MoFaError::ConfigError("Gemini API key not set".to_string()))?;

                let mut g_cfg = GeminiConfig::new(api_key);
                if let Some(model) = config.model.clone() {
                    g_cfg = g_cfg.with_model(model);
                }
                if let Some(base_url) = config.base_url.clone() {
                    g_cfg = g_cfg.with_base_url(base_url);
                }
                if let Some(temp) = config.temperature {
                    g_cfg = g_cfg.with_temperature(temp);
                }
                if let Some(tokens) = config.max_tokens {
                    g_cfg = g_cfg.with_max_tokens(tokens);
                }

                Arc::new(GeminiProvider::with_config(g_cfg))
            }
        };

        builder = builder.with_provider(provider);

        if let Some(temp) = config.temperature {
            builder = builder.with_temperature(temp);
        }
        if let Some(tokens) = config.max_tokens {
            builder = builder.with_max_tokens(tokens);
        }
        if let Some(prompt) = config.system_prompt {
            builder = builder.with_system_prompt(prompt);
        }

        let inner_agent = builder
            .try_build()
            .map_err(|e| MoFaError::ConfigError(e.to_string()))?;

        Ok(Self {
            agent_id,
            name,
            inner: Arc::new(RwLock::new(inner_agent)),
            _inner: std::marker::PhantomData,
            runtime: Arc::new(runtime),
            _runtime: std::marker::PhantomData,
        })
    }

    /// Get agent ID
    pub fn agent_id(&self) -> Result<String, MoFaError> {
        Ok(self.agent_id.clone())
    }

    /// Get agent name
    pub fn name(&self) -> Result<String, MoFaError> {
        Ok(self.name.clone())
    }

    /// Simple Q&A (no context retention)
    pub fn ask(&self, question: String) -> Result<String, MoFaError> {
        self.runtime.block_on(async {
            let agent = self.inner.read().await;
            agent
                .ask(&question)
                .await
                .map_err(|e| MoFaError::LLMError(e.to_string()))
        })
    }

    /// Multi-turn chat (with context retention)
    pub fn chat(&self, message: String) -> Result<String, MoFaError> {
        self.runtime.block_on(async {
            let agent = self.inner.read().await;
            agent
                .chat(&message)
                .await
                .map_err(|e| MoFaError::LLMError(e.to_string()))
        })
    }

    /// Clear conversation history
    pub fn clear_history(&self) {
        self.runtime.block_on(async {
            let agent = self.inner.read().await;
            agent.clear_history().await;
        });
    }

    /// Get conversation history
    pub fn get_history(&self) -> Vec<ChatMessage> {
        self.runtime.block_on(async {
            let agent = self.inner.read().await;
            agent
                .history()
                .await
                .iter()
                .map(|msg| {
                    let role = match msg.role {
                        mofa_foundation::llm::Role::System => ChatRole::System,
                        mofa_foundation::llm::Role::User => ChatRole::User,
                        mofa_foundation::llm::Role::Assistant => ChatRole::Assistant,
                        _ => ChatRole::User,
                    };
                    let content = msg
                        .content
                        .as_ref()
                        .map(|c| match c {
                            mofa_foundation::llm::MessageContent::Text(s) => s.clone(),
                            _ => String::new(),
                        })
                        .unwrap_or_default();
                    ChatMessage { role, content }
                })
                .collect()
        })
    }

    /// Get structured output info (placeholder until agent tracks last output)
    pub fn get_last_output(&self) -> Result<AgentOutputInfo, MoFaError> {
        Err(MoFaError::RuntimeError(
            "get_last_output is not yet supported: LLMAgent does not persist structured output in this API".to_string(),
        ))
    }
}

// =============================================================================
// LLM Agent Builder Implementation
// =============================================================================

/// Builder state for storing configuration
#[derive(Debug, Clone, Default)]
struct BuilderState {
    agent_id: Option<String>,
    name: Option<String>,
    system_prompt: Option<String>,
    temperature: Option<f32>,
    max_tokens: Option<u32>,
    session_id: Option<String>,
    user_id: Option<String>,
    tenant_id: Option<String>,
    context_window_size: Option<usize>,
    openai_api_key: Option<String>,
    openai_base_url: Option<String>,
    openai_model: Option<String>,
}

/// LLM Agent Builder - fluent builder for creating LLMAgent instances
///
/// This is the primary interface for building LLMAgent instances from Python,
/// Kotlin, Swift, and Java.
pub struct LLMAgentBuilder {
    state: Arc<StdMutex<BuilderState>>,
    runtime: Arc<Runtime>,
}

impl LLMAgentBuilder {
    /// Create a new builder
    pub(crate) fn create() -> Result<Arc<Self>, MoFaError> {
        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        Ok(Arc::new(Self {
            state: Arc::new(StdMutex::new(BuilderState::default())),
            runtime: Arc::new(runtime),
        }))
    }

    /// Set agent ID
    pub fn set_id(self: Arc<Self>, id: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.agent_id = Some(id);
        drop(state);
        self
    }

    /// Set agent name
    pub fn set_name(self: Arc<Self>, name: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.name = Some(name);
        drop(state);
        self
    }

    /// Set system prompt
    pub fn set_system_prompt(self: Arc<Self>, prompt: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.system_prompt = Some(prompt);
        drop(state);
        self
    }

    /// Set temperature
    pub fn set_temperature(self: Arc<Self>, temperature: f32) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.temperature = Some(temperature);
        drop(state);
        self
    }

    /// Set max tokens
    pub fn set_max_tokens(self: Arc<Self>, max_tokens: u32) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.max_tokens = Some(max_tokens);
        drop(state);
        self
    }

    /// Set initial session ID
    pub fn set_session_id(self: Arc<Self>, session_id: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.session_id = Some(session_id);
        drop(state);
        self
    }

    /// Set user ID
    pub fn set_user_id(self: Arc<Self>, user_id: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.user_id = Some(user_id);
        drop(state);
        self
    }

    /// Set tenant ID
    pub fn set_tenant_id(self: Arc<Self>, tenant_id: String) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.tenant_id = Some(tenant_id);
        drop(state);
        self
    }

    /// Set context window size (in rounds)
    pub fn set_context_window_size(self: Arc<Self>, size: u32) -> Arc<Self> {
        let mut state = self.state.lock().unwrap();
        state.context_window_size = Some(size as usize);
        drop(state);
        self
    }

    /// Set OpenAI provider
    pub fn set_openai_provider(
        self: Arc<Self>,
        api_key: String,
        base_url: Option<String>,
        model: Option<String>,
    ) -> Result<Arc<Self>, MoFaError> {
        let mut state = self.state.lock().unwrap();
        state.openai_api_key = Some(api_key);
        state.openai_base_url = base_url;
        state.openai_model = model;
        drop(state);
        Ok(self)
    }

    /// Build the LLMAgent synchronously
    pub fn build(self: Arc<Self>) -> Result<Arc<LLMAgent>, MoFaError> {
        use mofa_foundation::llm::{LLMAgentBuilder, OpenAIConfig, OpenAIProvider};
        use std::sync::Arc as StdArc;

        let state = self.state.lock().unwrap();

        let agent_id = state
            .agent_id
            .clone()
            .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());

        let mut builder = LLMAgentBuilder::new().with_id(&agent_id);

        if let Some(ref name) = state.name {
            builder = builder.with_name(name);
        }
        if let Some(ref prompt) = state.system_prompt {
            builder = builder.with_system_prompt(prompt);
        }
        if let Some(temp) = state.temperature {
            builder = builder.with_temperature(temp);
        }
        if let Some(tokens) = state.max_tokens {
            builder = builder.with_max_tokens(tokens);
        }
        if let Some(ref session_id) = state.session_id {
            builder = builder.with_session_id(session_id);
        }
        if let Some(ref user_id) = state.user_id {
            builder = builder.with_user(user_id);
        }
        if let Some(ref tenant_id) = state.tenant_id {
            builder = builder.with_tenant(tenant_id);
        }
        if let Some(size) = state.context_window_size {
            builder = builder.with_sliding_window(size);
        }
        if let Some(ref api_key) = state.openai_api_key {
            let mut config = OpenAIConfig::new(api_key.clone());
            if let Some(ref base_url) = state.openai_base_url {
                config = config.with_base_url(base_url);
            }
            if let Some(ref model) = state.openai_model {
                config = config.with_model(model);
            }
            let provider = StdArc::new(OpenAIProvider::with_config(config));
            builder = builder.with_provider(provider);
        }

        drop(state);

        let inner_agent = builder
            .try_build()
            .map_err(|e| MoFaError::ConfigError(e.to_string()))?;

        let agent_id = inner_agent.config().agent_id.clone();
        let name = inner_agent.config().name.clone();

        Ok(Arc::new(LLMAgent {
            agent_id,
            name,
            inner: Arc::new(RwLock::new(inner_agent)),
            _inner: std::marker::PhantomData,
            runtime: self.runtime.clone(),
            _runtime: std::marker::PhantomData,
        }))
    }
}

// =============================================================================
// Session Implementation
// =============================================================================

/// A conversation session holding messages and metadata.
/// Wraps mofa_foundation::agent::session::Session for FFI.
pub struct Session {
    inner: StdMutex<mofa_foundation::agent::session::Session>,
}

impl Session {
    /// Create a new empty session
    pub fn new(key: String) -> Self {
        Self {
            inner: StdMutex::new(mofa_foundation::agent::session::Session::new(key)),
        }
    }

    /// Get the session key
    pub fn get_key(&self) -> String {
        self.inner.lock().unwrap().key.clone()
    }

    /// Add a message to the session
    pub fn add_message(&self, role: String, content: String) {
        self.inner.lock().unwrap().add_message(role, content);
    }

    /// Get message history (most recent N messages)
    pub fn get_history(&self, max_messages: u32) -> Vec<SessionMessageInfo> {
        let session = self.inner.lock().unwrap();
        session
            .get_history(max_messages as usize)
            .iter()
            .map(|msg| SessionMessageInfo {
                role: msg.role.clone(),
                content: msg.content.clone(),
                timestamp: msg.timestamp.to_rfc3339(),
            })
            .collect()
    }

    /// Clear all messages
    pub fn clear(&self) {
        self.inner.lock().unwrap().clear();
    }

    /// Get the number of messages
    pub fn message_count(&self) -> u32 {
        self.inner.lock().unwrap().len() as u32
    }

    /// Check if empty
    pub fn is_empty(&self) -> bool {
        self.inner.lock().unwrap().is_empty()
    }

    /// Set metadata value (JSON string)
    pub fn set_metadata(&self, key: String, value_json: String) -> Result<(), MoFaError> {
        let value: serde_json::Value = serde_json::from_str(&value_json).map_err(|e| {
            MoFaError::InvalidArgument(format!("Invalid JSON for metadata value: {}", e))
        })?;
        self.inner.lock().unwrap().metadata.insert(key, value);
        Ok(())
    }

    /// Get metadata value as JSON string
    pub fn get_metadata(&self, key: String) -> Option<String> {
        self.inner
            .lock()
            .unwrap()
            .metadata
            .get(&key)
            .map(|v| v.to_string())
    }

    /// Convert to the inner foundation Session (for saving)
    fn to_inner(&self) -> mofa_foundation::agent::session::Session {
        self.inner.lock().unwrap().clone()
    }

    /// Create from an inner foundation Session
    fn from_inner(session: mofa_foundation::agent::session::Session) -> Arc<Self> {
        Arc::new(Self {
            inner: StdMutex::new(session),
        })
    }
}

// =============================================================================
// Session Manager Implementation
// =============================================================================

/// Manages conversation sessions with pluggable storage
pub struct SessionManager {
    inner: Arc<RwLock<mofa_foundation::agent::session::SessionManager>>,
    runtime: Arc<Runtime>,
}

impl SessionManager {
    /// Create a new in-memory session manager
    /// Internal fallible constructor
    pub(crate) fn try_new_in_memory() -> Result<Self, MoFaError> {
        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        let storage = Box::new(mofa_foundation::agent::session::MemorySessionStorage::new());
        let manager = mofa_foundation::agent::session::SessionManager::with_storage(storage);
        Ok(Self {
            inner: Arc::new(RwLock::new(manager)),
            runtime: Arc::new(runtime),
        })
    }

    /// FFI-safe infallible constructor. Logs error and aborts if runtime creation fails.
    pub fn new_in_memory() -> Self {
        match Self::try_new_in_memory() {
            Ok(manager) => manager,
            Err(e) => {
                eprintln!(
                    "SessionManager::new_in_memory: failed to create in-memory session manager: {}",
                    e
                );
                std::process::abort();
            }
        }
    }

    /// Create a file-backed session manager (JSONL storage)
    pub fn new_with_storage(workspace_path: String) -> Result<Self, MoFaError> {
        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;

        let manager = runtime
            .block_on(mofa_foundation::agent::session::SessionManager::with_jsonl(
                &workspace_path,
            ))
            .map_err(|e| MoFaError::SessionError(e.to_string()))?;

        Ok(Self {
            inner: Arc::new(RwLock::new(manager)),
            runtime: Arc::new(runtime),
        })
    }

    /// Get or create a session by key
    pub fn get_or_create(&self, key: String) -> Result<Arc<Session>, MoFaError> {
        let session = self.runtime.block_on(async {
            let manager = self.inner.read().await;
            manager.get_or_create(&key).await
        });
        Ok(Session::from_inner(session))
    }

    /// Get a session by key (returns None if not found)
    pub fn get_session(&self, key: String) -> Result<Option<Arc<Session>>, MoFaError> {
        let result = self.runtime.block_on(async {
            let manager = self.inner.read().await;
            manager.get(&key).await
        });
        match result {
            Ok(Some(session)) => Ok(Some(Session::from_inner(session))),
            Ok(None) => Ok(None),
            Err(e) => Err(MoFaError::SessionError(e.to_string())),
        }
    }

    /// Save a session to storage
    pub fn save_session(&self, session: Arc<Session>) -> Result<(), MoFaError> {
        let inner_session = session.to_inner();
        self.runtime
            .block_on(async {
                let manager = self.inner.read().await;
                manager.save(&inner_session).await
            })
            .map_err(|e| MoFaError::SessionError(e.to_string()))
    }

    /// Delete a session by key
    pub fn delete_session(&self, key: String) -> Result<bool, MoFaError> {
        self.runtime
            .block_on(async {
                let manager = self.inner.read().await;
                manager.delete(&key).await
            })
            .map_err(|e| MoFaError::SessionError(e.to_string()))
    }

    /// List all session keys
    pub fn list_sessions(&self) -> Result<Vec<String>, MoFaError> {
        self.runtime
            .block_on(async {
                let manager = self.inner.read().await;
                manager.list().await
            })
            .map_err(|e| MoFaError::SessionError(e.to_string()))
    }
}

// =============================================================================
// Tool Registry Implementation
// =============================================================================

/// Adapter that wraps a foreign FfiToolCallback into the kernel Tool trait
struct CallbackToolAdapter {
    callback: Box<dyn FfiToolCallback>,
    /// Cached name to avoid `Box::leak` on every `name()` call
    cached_name: String,
    /// Cached description to avoid `Box::leak` on every `description()` call
    cached_description: String,
}

impl CallbackToolAdapter {
    fn new(callback: Box<dyn FfiToolCallback>) -> Self {
        let cached_name = callback.name();
        let cached_description = callback.description();
        Self {
            callback,
            cached_name,
            cached_description,
        }
    }
}

#[async_trait::async_trait]
impl mofa_kernel::agent::components::tool::Tool for CallbackToolAdapter {
    fn name(&self) -> &str {
        &self.cached_name
    }

    fn description(&self) -> &str {
        &self.cached_description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let json_str = self.callback.parameters_schema_json();
        serde_json::from_str(&json_str).unwrap_or(serde_json::Value::Object(Default::default()))
    }

    async fn execute(
        &self,
        input: mofa_kernel::agent::components::tool::ToolInput,
        _ctx: &mofa_kernel::agent::context::AgentContext,
    ) -> mofa_kernel::agent::components::tool::ToolResult {
        let arguments_json = input.arguments.to_string();
        let result = self.callback.execute(arguments_json);
        ffi_tool_result_to_tool_result(result)
    }
}

/// Adapter that wraps a context-aware foreign callback into the kernel Tool trait.
struct ContextCallbackToolAdapter {
    callback: Box<dyn FfiContextToolCallback>,
    cached_name: String,
    cached_description: String,
}

impl ContextCallbackToolAdapter {
    fn new(callback: Box<dyn FfiContextToolCallback>) -> Self {
        let cached_name = callback.name();
        let cached_description = callback.description();
        Self {
            callback,
            cached_name,
            cached_description,
        }
    }
}

#[async_trait::async_trait]
impl mofa_kernel::agent::components::tool::Tool for ContextCallbackToolAdapter {
    fn name(&self) -> &str {
        &self.cached_name
    }

    fn description(&self) -> &str {
        &self.cached_description
    }

    fn parameters_schema(&self) -> serde_json::Value {
        let json_str = self.callback.parameters_schema_json();
        serde_json::from_str(&json_str).unwrap_or(serde_json::Value::Object(Default::default()))
    }

    async fn execute(
        &self,
        input: mofa_kernel::agent::components::tool::ToolInput,
        _ctx: &mofa_kernel::agent::context::AgentContext,
    ) -> mofa_kernel::agent::components::tool::ToolResult {
        let context = FfiToolContext {
            approval_status: Some("not_required".to_string()),
            ..FfiToolContext::default()
        };
        let result = self
            .callback
            .execute_with_context(input.arguments.to_string(), context);
        ffi_tool_result_to_tool_result(result)
    }

    async fn execute_with_context(
        &self,
        input: mofa_kernel::agent::components::tool::ToolInput,
        _ctx: &mofa_kernel::agent::context::AgentContext,
        tool_ctx: &mofa_kernel::agent::components::ToolContext,
    ) -> mofa_kernel::agent::components::tool::ToolResult {
        let result = self
            .callback
            .execute_with_context(input.arguments.to_string(), FfiToolContext::from(tool_ctx));
        ffi_tool_result_to_tool_result(result)
    }
}

fn ffi_tool_result_to_tool_result(
    result: FfiToolResult,
) -> mofa_kernel::agent::components::tool::ToolResult {
    if result.success {
        let output = serde_json::from_str(&result.output_json)
            .unwrap_or(serde_json::Value::String(result.output_json));
        mofa_kernel::agent::components::tool::ToolResult::success(output)
    } else {
        mofa_kernel::agent::components::tool::ToolResult::failure(
            result
                .error
                .unwrap_or_else(|| "Unknown tool error".to_string()),
        )
    }
}

/// Registry for managing tools that agents can invoke
pub struct ToolRegistry {
    inner: StdMutex<mofa_foundation::agent::components::tool::SimpleToolRegistry>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    /// Create a new empty tool registry
    pub fn new() -> Self {
        Self {
            inner: StdMutex::new(
                mofa_foundation::agent::components::tool::SimpleToolRegistry::new(),
            ),
        }
    }

    /// Register a foreign-language tool via callback
    pub fn register_tool(&self, tool: Box<dyn FfiToolCallback>) -> Result<(), MoFaError> {
        use mofa_kernel::agent::components::tool::{ToolExt, ToolRegistry as _};
        let adapter = CallbackToolAdapter::new(tool);
        let tool_arc = adapter.into_dynamic();
        self.inner
            .lock()
            .unwrap()
            .register(tool_arc)
            .map_err(|e: mofa_kernel::agent::error::AgentError| MoFaError::ToolError(e.to_string()))
    }

    /// Register a context-aware foreign-language tool via callback.
    pub fn register_tool_with_context(
        &self,
        tool: Box<dyn FfiContextToolCallback>,
    ) -> Result<(), MoFaError> {
        use mofa_kernel::agent::components::tool::{ToolExt, ToolRegistry as _};
        let adapter = ContextCallbackToolAdapter::new(tool);
        let tool_arc = adapter.into_dynamic();
        self.inner
            .lock()
            .unwrap()
            .register(tool_arc)
            .map_err(|e: mofa_kernel::agent::error::AgentError| MoFaError::ToolError(e.to_string()))
    }

    /// Unregister a tool by name
    pub fn unregister_tool(&self, name: String) -> Result<bool, MoFaError> {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;
        self.inner
            .lock()
            .unwrap()
            .unregister(&name)
            .map_err(|e: mofa_kernel::agent::error::AgentError| MoFaError::ToolError(e.to_string()))
    }

    /// List all registered tools
    pub fn list_tools(&self) -> Vec<ToolInfo> {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;
        self.inner
            .lock()
            .unwrap()
            .list()
            .into_iter()
            .map(|desc| ToolInfo {
                name: desc.name,
                description: desc.description,
                parameters_schema_json: desc.parameters_schema.to_string(),
            })
            .collect()
    }

    /// Get tool names
    pub fn list_tool_names(&self) -> Vec<String> {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;
        self.inner.lock().unwrap().list_names()
    }

    /// Check if a tool exists
    pub fn has_tool(&self, name: String) -> bool {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;
        self.inner.lock().unwrap().contains(&name)
    }

    /// Get the number of registered tools
    pub fn tool_count(&self) -> u32 {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;
        self.inner.lock().unwrap().count() as u32
    }

    /// Execute a tool by name with JSON arguments
    pub fn execute_tool(
        &self,
        name: String,
        arguments_json: String,
    ) -> Result<FfiToolResult, MoFaError> {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;

        let registry = self.inner.lock().unwrap();
        let tool = registry
            .get(&name)
            .ok_or_else(|| MoFaError::ToolError(format!("Tool not found: {}", name)))?;

        let arguments: serde_json::Value = serde_json::from_str(&arguments_json)
            .map_err(|e| MoFaError::InvalidArgument(format!("Invalid JSON arguments: {}", e)))?;

        // Execute synchronously using a runtime
        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;

        let ctx = mofa_kernel::agent::context::AgentContext::new("ffi-execution");
        let result = runtime.block_on(tool.execute_dynamic(arguments, &ctx));

        match result {
            Ok(output) => Ok(FfiToolResult {
                success: true,
                output_json: output.to_string(),
                error: None,
            }),
            Err(e) => Ok(FfiToolResult {
                success: false,
                output_json: "{}".to_string(),
                error: Some(e.to_string()),
            }),
        }
    }

    /// Execute a tool by name with JSON arguments under a governance context.
    ///
    /// Context-aware callbacks registered with [`Self::register_tool_with_context`]
    /// receive the full converted [`FfiToolContext`]. Legacy `FfiToolCallback`
    /// implementations retain their arguments-only `execute` signature and see
    /// the default context.
    pub fn execute_tool_with_context(
        &self,
        name: String,
        arguments_json: String,
        context: FfiToolContext,
    ) -> Result<FfiToolResult, MoFaError> {
        use mofa_kernel::agent::components::tool::ToolRegistry as _;

        let tool_ctx = context.into_tool_context()?;
        let registry = self.inner.lock().unwrap();
        let tool = registry
            .get(&name)
            .ok_or_else(|| MoFaError::ToolError(format!("Tool not found: {}", name)))?;

        let arguments: serde_json::Value = serde_json::from_str(&arguments_json)
            .map_err(|e| MoFaError::InvalidArgument(format!("Invalid JSON arguments: {}", e)))?;

        let runtime =
            tokio::runtime::Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        let ctx = mofa_kernel::agent::context::AgentContext::new("ffi-execution");
        let result =
            runtime.block_on(tool.execute_dynamic_with_context(arguments, &ctx, &tool_ctx));

        match result {
            Ok(output) => Ok(FfiToolResult {
                success: true,
                output_json: output.to_string(),
                error: None,
            }),
            Err(e) => Ok(FfiToolResult {
                success: false,
                output_json: "{}".to_string(),
                error: Some(e.to_string()),
            }),
        }
    }
}

// =============================================================================
// Workflow Runtime Service
// =============================================================================

/// Durable workflow runtime exposed over UniFFI.
///
/// JSON-valued methods accept and return serialized JSON so generated bindings
/// do not depend on the Rust definition schema types.
pub struct WorkflowRuntimeService {
    runtime: mofa_foundation::workflow::WorkflowRuntime,
    tenant_id: uuid::Uuid,
    tokio_runtime: Arc<Runtime>,
}

impl WorkflowRuntimeService {
    /// Connect to PostgreSQL and bind the service to one tenant.
    pub fn new_postgres(
        database_url: String,
        schema: Option<String>,
        tenant_id: String,
    ) -> Result<Self, MoFaError> {
        use mofa_foundation::workflow::{PostgresWorkflowRuntimeStore, WorkflowRuntime};

        let tenant_id = uuid::Uuid::parse_str(tenant_id.trim())
            .map_err(|e| MoFaError::InvalidArgument(format!("Invalid tenant_id: {e}")))?;
        let tokio_runtime = Runtime::new().map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        let store = tokio_runtime
            .block_on(async {
                match schema
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    Some(schema) => {
                        PostgresWorkflowRuntimeStore::connect_with_schema(&database_url, schema)
                            .await
                    }
                    None => PostgresWorkflowRuntimeStore::connect(&database_url).await,
                }
            })
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        tokio_runtime
            .block_on(store.run_migrations())
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        let runtime = WorkflowRuntime::new(Arc::new(store));
        Ok(Self {
            runtime,
            tenant_id,
            tokio_runtime: Arc::new(tokio_runtime),
        })
    }

    /// Save (create or replace) a workflow definition and activate its version.
    pub fn save_definition(&self, definition_json: String) -> Result<String, MoFaError> {
        let definition =
            mofa_foundation::workflow::parse_definition_document(&definition_json, Some("json"))
                .map_err(|e| MoFaError::InvalidArgument(e.to_string()))?;
        let record = self
            .tokio_runtime
            .block_on(self.runtime.save_definition(self.tenant_id, &definition))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&record)
    }

    /// List latest definitions for the tenant as a JSON array.
    pub fn list_definitions(&self) -> Result<String, MoFaError> {
        let records = self
            .tokio_runtime
            .block_on(self.runtime.list_definitions(self.tenant_id))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&records)
    }

    /// Get the active definition for a workflow (or a specific version).
    pub fn get_definition(
        &self,
        workflow_id: String,
        version: Option<String>,
    ) -> Result<String, MoFaError> {
        let record = self
            .tokio_runtime
            .block_on(
                self.runtime
                    .get_definition(self.tenant_id, &workflow_id, version.as_deref()),
            )
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&record)
    }

    /// List all versions of a workflow as a JSON array.
    pub fn list_versions(&self, workflow_id: String) -> Result<String, MoFaError> {
        let versions = self
            .tokio_runtime
            .block_on(self.runtime.list_versions(self.tenant_id, &workflow_id))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&versions)
    }

    /// Activate a stored version for future runs.
    pub fn activate_version(
        &self,
        workflow_id: String,
        version: String,
    ) -> Result<String, MoFaError> {
        let summary = self
            .tokio_runtime
            .block_on(
                self.runtime
                    .activate_version(self.tenant_id, &workflow_id, &version),
            )
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&summary)
    }

    /// Start a run and return `{ run, replayed }` JSON.
    pub fn start_run(
        &self,
        workflow_id: String,
        input_json: String,
        version: Option<String>,
        idempotency_key: Option<String>,
        wait: bool,
    ) -> Result<String, MoFaError> {
        use mofa_foundation::workflow::StartRunOptions;
        let input = parse_json(&input_json, "input_json")?;
        let result = self
            .tokio_runtime
            .block_on(self.runtime.start_run(StartRunOptions {
                tenant_id: self.tenant_id,
                workflow_id,
                version,
                input,
                idempotency_key,
                created_by: None,
                wait,
            }))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        serde_json::to_string(&serde_json::json!({
            "run": result.run,
            "replayed": result.replayed,
        }))
        .map_err(|e| MoFaError::RuntimeError(e.to_string()))
    }

    /// Fetch a run by ID as JSON.
    pub fn get_run(&self, run_id: String) -> Result<String, MoFaError> {
        let run_id = parse_uuid(&run_id, "run_id")?;
        let run = self
            .tokio_runtime
            .block_on(self.runtime.get_run(self.tenant_id, run_id))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&run)
    }

    /// Cancel a run and return the updated run JSON.
    pub fn cancel_run(&self, run_id: String) -> Result<String, MoFaError> {
        let run_id = parse_uuid(&run_id, "run_id")?;
        let run = self
            .tokio_runtime
            .block_on(self.runtime.cancel_run(self.tenant_id, run_id))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&run)
    }

    /// Resume a paused run with external input JSON.
    pub fn resume_run(
        &self,
        run_id: String,
        node_id: Option<String>,
        input_json: String,
    ) -> Result<String, MoFaError> {
        use mofa_foundation::workflow::ResumeRunOptions;
        let run_id = parse_uuid(&run_id, "run_id")?;
        let input = parse_json(&input_json, "input_json")?;
        let run = self
            .tokio_runtime
            .block_on(self.runtime.resume_run(ResumeRunOptions {
                tenant_id: self.tenant_id,
                run_id,
                node_id,
                input,
            }))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&run)
    }

    /// Replay a terminal run and return `{ source_run_id, run, replayed }` JSON.
    pub fn replay_run(
        &self,
        run_id: String,
        version: Option<String>,
        idempotency_key: Option<String>,
        wait: bool,
    ) -> Result<String, MoFaError> {
        use mofa_foundation::workflow::ReplayRunOptions;
        let run_id = parse_uuid(&run_id, "run_id")?;
        let result = self
            .tokio_runtime
            .block_on(self.runtime.replay_run(ReplayRunOptions {
                tenant_id: self.tenant_id,
                run_id,
                version,
                idempotency_key,
                created_by: None,
                wait,
            }))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        serde_json::to_string(&serde_json::json!({
            "source_run_id": result.source_run_id,
            "run": result.run,
            "replayed": result.replayed,
        }))
        .map_err(|e| MoFaError::RuntimeError(e.to_string()))
    }

    /// List events for a run after a sequence cursor as a JSON array.
    pub fn list_events(
        &self,
        run_id: String,
        after_seq: i64,
        limit: i32,
    ) -> Result<String, MoFaError> {
        let run_id = parse_uuid(&run_id, "run_id")?;
        let events = self
            .tokio_runtime
            .block_on(self.runtime.list_events(
                self.tenant_id,
                run_id,
                after_seq,
                i64::from(limit).clamp(1, 1000),
            ))
            .map_err(|e| MoFaError::RuntimeError(e.to_string()))?;
        to_json(&events)
    }
}

fn parse_json(input: &str, field: &str) -> Result<serde_json::Value, MoFaError> {
    serde_json::from_str(input)
        .map_err(|e| MoFaError::InvalidArgument(format!("Invalid JSON for {field}: {e}")))
}

fn parse_uuid(input: &str, field: &str) -> Result<uuid::Uuid, MoFaError> {
    uuid::Uuid::parse_str(input.trim())
        .map_err(|e| MoFaError::InvalidArgument(format!("Invalid UUID for {field}: {e}")))
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<String, MoFaError> {
    serde_json::to_string(value).map_err(|e| MoFaError::RuntimeError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_last_output_returns_explicit_runtime_error() {
        let config = LLMConfig {
            provider: LLMProviderType::Ollama,
            model: Some("llama2".to_string()),
            api_key: None,
            base_url: None,
            deployment: None,
            temperature: Some(0.2),
            max_tokens: Some(128),
            system_prompt: Some("You are a test agent".to_string()),
        };

        let agent = LLMAgent::from_config(
            config,
            "ffi-test-agent".to_string(),
            "FFI Test Agent".to_string(),
        )
        .expect("ollama config should build without network calls");

        let err = agent
            .get_last_output()
            .expect_err("get_last_output should return explicit unsupported error");

        let msg = err.to_string();
        assert!(msg.contains("Runtime error:"));
        assert!(msg.contains("get_last_output is not yet supported"));
    }

    struct EchoCallback;

    impl FfiToolCallback for EchoCallback {
        fn name(&self) -> String {
            "ffi_echo".to_string()
        }

        fn description(&self) -> String {
            "Echo the arguments".to_string()
        }

        fn parameters_schema_json(&self) -> String {
            r#"{"type":"object"}"#.to_string()
        }

        fn execute(&self, arguments_json: String) -> FfiToolResult {
            FfiToolResult {
                success: true,
                output_json: arguments_json,
                error: None,
            }
        }
    }

    fn sample_tool_context() -> FfiToolContext {
        FfiToolContext {
            tenant_id: Some("tenant-1".to_string()),
            user_id: Some("user-1".to_string()),
            session_id: Some("session-1".to_string()),
            task_id: Some("task-1".to_string()),
            agent_id: Some("agent-1".to_string()),
            run_id: Some("run-1".to_string()),
            node_id: Some("node-1".to_string()),
            tool_call_id: Some("call-1".to_string()),
            permissions: vec!["data:read".to_string(), "data:*".to_string()],
            approval_status: Some("approved".to_string()),
            idempotency_key: Some("idem-1".to_string()),
            timeout_ms: Some(30_000),
            metadata_json: Some(r#"{"trace":"abc","attempt":2}"#.to_string()),
        }
    }

    #[test]
    fn ffi_tool_context_converts_governance_fields() {
        use mofa_kernel::agent::components::ToolApprovalStatus;

        let before = chrono::Utc::now();
        let ctx = sample_tool_context()
            .into_tool_context()
            .expect("valid context");
        assert_eq!(ctx.tenant_id.as_deref(), Some("tenant-1"));
        assert_eq!(ctx.tool_call_id.as_deref(), Some("call-1"));
        assert!(ctx.has_permission("data:write"));
        assert!(ctx.has_permission("data:read"));
        assert_eq!(ctx.approval_status, ToolApprovalStatus::Approved);
        assert_eq!(ctx.idempotency_key.as_deref(), Some("idem-1"));
        assert_eq!(ctx.metadata_str("trace"), Some("abc"));
        assert_eq!(ctx.metadata.get("attempt"), Some(&serde_json::json!(2)));
        let deadline = ctx.deadline.expect("deadline derived from timeout_ms");
        assert!(deadline > before + chrono::Duration::milliseconds(29_000));
        assert!(deadline <= chrono::Utc::now() + chrono::Duration::milliseconds(30_500));
    }

    #[test]
    fn ffi_tool_context_rejects_invalid_approval_and_metadata() {
        let mut bad_status = sample_tool_context();
        bad_status.approval_status = Some("maybe".to_string());
        let err = bad_status.into_tool_context().unwrap_err();
        assert!(err.to_string().contains("unsupported approval_status"));

        let mut bad_metadata = sample_tool_context();
        bad_metadata.metadata_json = Some("not-json".to_string());
        let err = bad_metadata.into_tool_context().unwrap_err();
        assert!(err.to_string().contains("metadata"));

        let mut bad_array = sample_tool_context();
        bad_array.metadata_json = Some("[1,2]".to_string());
        let err = bad_array.into_tool_context().unwrap_err();
        assert!(err.to_string().contains("metadata"));
    }

    #[test]
    fn execute_tool_with_context_propagates_valid_context() {
        let registry = ToolRegistry::new();
        registry
            .register_tool(Box::new(EchoCallback))
            .expect("register callback");
        let result = registry
            .execute_tool_with_context(
                "ffi_echo".to_string(),
                r#"{"order_id":7}"#.to_string(),
                sample_tool_context(),
            )
            .expect("tool call should succeed");
        assert!(result.success);
        let output: serde_json::Value = serde_json::from_str(&result.output_json).unwrap();
        assert_eq!(output["order_id"], 7);
        assert!(result.error.is_none());

        let err = registry
            .execute_tool_with_context(
                "ffi_echo".to_string(),
                "{}".to_string(),
                FfiToolContext {
                    approval_status: Some("invalid".to_string()),
                    ..Default::default()
                },
            )
            .expect_err("invalid approval status should be rejected");
        assert!(err.to_string().contains("unsupported approval_status"));
    }

    struct ContextEchoCallback;

    impl FfiContextToolCallback for ContextEchoCallback {
        fn name(&self) -> String {
            "ffi_ctx_echo".to_string()
        }

        fn description(&self) -> String {
            "Echo arguments and governance context".to_string()
        }

        fn parameters_schema_json(&self) -> String {
            r#"{"type":"object"}"#.to_string()
        }

        fn execute_with_context(
            &self,
            arguments_json: String,
            context: FfiToolContext,
        ) -> FfiToolResult {
            let arguments: serde_json::Value =
                serde_json::from_str(&arguments_json).unwrap_or(serde_json::Value::Null);
            let output = serde_json::json!({
                "arguments": arguments,
                "tenant_id": context.tenant_id,
                "user_id": context.user_id,
                "session_id": context.session_id,
                "tool_call_id": context.tool_call_id,
                "permissions": context.permissions,
                "approval_status": context.approval_status,
                "idempotency_key": context.idempotency_key,
                "timeout_ms": context.timeout_ms,
                "metadata_json": context.metadata_json,
            });
            FfiToolResult {
                success: true,
                output_json: output.to_string(),
                error: None,
            }
        }
    }

    #[test]
    fn context_callback_receives_governance_context() {
        use mofa_kernel::agent::components::ToolContext;

        let registry = ToolRegistry::new();
        registry
            .register_tool_with_context(Box::new(ContextEchoCallback))
            .expect("register context callback");
        assert!(registry.has_tool("ffi_ctx_echo".to_string()));

        let kernel_ctx: ToolContext = sample_tool_context()
            .into_tool_context()
            .expect("valid context");
        let converted = FfiToolContext::from(&kernel_ctx);
        assert_eq!(converted.tenant_id.as_deref(), Some("tenant-1"));
        assert_eq!(converted.approval_status.as_deref(), Some("approved"));
        assert_eq!(converted.permissions, vec!["data:read", "data:*"]);
        assert_eq!(converted.idempotency_key.as_deref(), Some("idem-1"));
        assert!(
            converted
                .timeout_ms
                .is_some_and(|timeout| timeout > 0 && timeout <= 30_000)
        );
        let metadata: serde_json::Value =
            serde_json::from_str(converted.metadata_json.as_deref().unwrap()).unwrap();
        assert_eq!(metadata["trace"], "abc");

        let result = registry
            .execute_tool_with_context(
                "ffi_ctx_echo".to_string(),
                r#"{"order_id":9}"#.to_string(),
                sample_tool_context(),
            )
            .expect("context callback call should succeed");
        assert!(result.success);
        let output: serde_json::Value = serde_json::from_str(&result.output_json).unwrap();
        assert_eq!(output["arguments"]["order_id"], 9);
        assert_eq!(output["tenant_id"], "tenant-1");
        assert_eq!(output["user_id"], "user-1");
        assert_eq!(output["session_id"], "session-1");
        assert_eq!(output["tool_call_id"], "call-1");
        assert_eq!(
            output["permissions"],
            serde_json::json!(["data:read", "data:*"])
        );
        assert_eq!(output["approval_status"], "approved");
        assert_eq!(output["idempotency_key"], "idem-1");
        let metadata: serde_json::Value =
            serde_json::from_str(output["metadata_json"].as_str().unwrap()).unwrap();
        assert_eq!(metadata["attempt"], 2);

        let default_result = registry
            .execute_tool("ffi_ctx_echo".to_string(), r#"{"plain":true}"#.to_string())
            .expect("legacy execute should reach context callback with defaults");
        let default_output: serde_json::Value =
            serde_json::from_str(&default_result.output_json).unwrap();
        assert_eq!(default_output["arguments"]["plain"], true);
        assert!(default_output["tenant_id"].is_null());
        assert_eq!(default_output["approval_status"], "not_required");
        assert_eq!(default_output["permissions"], serde_json::json!([]));
    }

    #[test]
    fn workflow_runtime_service_postgres_round_trip() {
        let Ok(url) = std::env::var("MOFA_TEST_DATABASE_URL") else {
            return;
        };
        if url.trim().is_empty() {
            return;
        }
        let schema = format!("mofa_ffi_wf_test_{}", uuid::Uuid::now_v7().simple());
        let tenant = uuid::Uuid::now_v7();
        let service = WorkflowRuntimeService::new_postgres(
            url.clone(),
            Some(schema.clone()),
            tenant.to_string(),
        )
        .expect("service should connect and migrate");

        let definition = |version: &str| {
            serde_json::json!({
                "metadata": {
                    "id": "ffi-flow",
                    "name": "FFI Flow",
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
            .to_string()
        };

        let saved: serde_json::Value =
            serde_json::from_str(&service.save_definition(definition("1")).unwrap()).unwrap();
        assert_eq!(saved["workflow_id"], "ffi-flow");
        assert_eq!(saved["version"], "1");
        let saved_v2: serde_json::Value =
            serde_json::from_str(&service.save_definition(definition("2")).unwrap()).unwrap();
        assert_eq!(saved_v2["version"], "2");

        let versions: serde_json::Value =
            serde_json::from_str(&service.list_versions("ffi-flow".to_string()).unwrap()).unwrap();
        let versions = versions.as_array().unwrap();
        assert_eq!(versions.len(), 2, "{versions:?}");
        assert!(
            versions
                .iter()
                .any(|v| v["version"] == "2" && v["active"] == true)
        );

        let activated: serde_json::Value = serde_json::from_str(
            &service
                .activate_version("ffi-flow".to_string(), "1".to_string())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(activated["version"], "1");
        assert_eq!(activated["active"], true);

        let active: serde_json::Value = serde_json::from_str(
            &service
                .get_definition("ffi-flow".to_string(), None)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(active["version"], "1");

        let run_result: serde_json::Value = serde_json::from_str(
            &service
                .start_run(
                    "ffi-flow".to_string(),
                    r#"{"amount":10}"#.to_string(),
                    None,
                    Some("ffi-run-1".to_string()),
                    true,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(run_result["replayed"], false);
        assert_eq!(run_result["run"]["status"], "completed");
        assert_eq!(run_result["run"]["workflow_version"], "1");
        let run_id = run_result["run"]["id"].as_str().unwrap().to_string();

        let fetched: serde_json::Value =
            serde_json::from_str(&service.get_run(run_id.clone()).unwrap()).unwrap();
        assert_eq!(fetched["id"], run_id);

        let replay: serde_json::Value = serde_json::from_str(
            &service
                .replay_run(
                    run_id.clone(),
                    Some("2".to_string()),
                    Some("ffi-replay-1".to_string()),
                    true,
                )
                .unwrap(),
        )
        .unwrap();
        assert_eq!(replay["source_run_id"], run_id);
        assert_eq!(replay["replayed"], false);
        assert_eq!(replay["run"]["workflow_version"], "2");
        assert_ne!(replay["run"]["id"], run_id);

        let events: serde_json::Value =
            serde_json::from_str(&service.list_events(run_id.clone(), 0, 200).unwrap()).unwrap();
        assert!(
            events
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event["event_type"] == "run_replayed"),
            "{events}"
        );

        drop(service);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async move {
            let admin = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .expect("connect cleanup pool");
            sqlx::query(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                .execute(&admin)
                .await
                .expect("drop test schema");
            admin.close().await;
        });
    }

    #[test]
    fn udl_contract_includes_required_ffi_surface() {
        // Contract guard: CI should fail when critical UDL entries drift from
        // the implemented UniFFI
        let udl = include_str!("mofa.udl");

        for required in [
            "dictionary LLMConfig",
            "[Throws=MoFaError, Name=from_config_file]",
            "[Throws=MoFaError, Name=from_config]",
            "LLMAgentBuilder set_openai_provider(",
            "dictionary FfiToolContext",
            "callback interface FfiContextToolCallback",
            "register_tool_with_context(",
            "execute_tool_with_context(",
            "interface WorkflowRuntimeService",
            "[Throws=MoFaError, Name=new_postgres]",
            "string replay_run(",
        ] {
            assert!(
                udl.contains(required),
                "missing required UDL contract marker: {required}"
            );
        }
    }
}
