//! Fluent builder for composing `AgentExecutor` instances.
//!
//! This module provides three types that together implement the agent
//! composition layer described in the AgentForge design:
//!
//! - [`AgentBuilder`]: fluent API for constructing an [`AgentExecutor`] from
//!   its components (LLM provider, tools, system prompt, workspace, config).
//! - [`AgentProfile`]: TOML/YAML-serializable configuration for an agent that
//!   can be stored in a file, version-controlled, and loaded at runtime.
//! - [`AgentRegistry`]: runtime registry mapping names to running
//!   [`AgentExecutor`] instances so orchestrators can look up agents without
//!   holding direct references.
//!
//! # Example
//!
//! ```rust,ignore
//! use mofa_foundation::agent::{
//!     AgentBuilder, AgentProfile, AgentRegistry, EchoTool, FileReadTool, HttpTool,
//!     SimpleToolRegistry, ToolRegistry, as_tool,
//! };
//!
//! // Build from code
//! let agent = AgentBuilder::new()
//!     .name("analyst")
//!     .system_prompt("You are a financial analyst.")
//!     .llm(llm_provider.clone())
//!     .with_tool(EchoTool)
//!     .model("gpt-4o")
//!     .build()
//!     .await?;
//!
//! // Resolve the tools requested by a TOML profile
//! let mut tools = SimpleToolRegistry::new();
//! tools.register(as_tool(HttpTool))?;
//! tools.register(as_tool(FileReadTool))?;
//! let profile = AgentProfile::from_toml(include_str!("analyst.toml"))?;
//! let agent2 = profile.to_builder().llm(llm_provider).build_with_registry(&tools).await?;
//!
//! // Register both in a registry
//! let mut registry = AgentRegistry::new();
//! registry.register("analyst", agent);
//! registry.register("analyst2", agent2);
//! ```

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use mofa_kernel::agent::components::tool::{DynTool, Tool, ToolExt, ToolRegistry};
use mofa_kernel::agent::error::{AgentError, AgentResult};
use mofa_kernel::agent::types::LLMProvider;

use crate::agent::executor::{AgentExecutor, AgentExecutorConfig};

// ============================================================================
// AgentBuilder
// ============================================================================

// ToolRegistry has a generic execute method, so erase only its lookup operation.
type ToolLookup<'a> = dyn Fn(&str) -> Option<Arc<dyn DynTool>> + Send + Sync + 'a;

/// Fluent builder for constructing [`AgentExecutor`] instances.
///
/// Supply an [`LLMProvider`] via [`llm`](Self::llm). If the builder or its
/// [`AgentProfile`] requests tools by name, supply a shared registry via
/// [`tool_registry`](Self::tool_registry) or borrow one with
/// [`build_with_registry`](Self::build_with_registry).
pub struct AgentBuilder {
    /// Agent display name
    pub(crate) name: String,
    /// Human-readable description
    pub(crate) description: Option<String>,
    /// Inline system prompt. Overrides the workspace bootstrap files when set.
    pub(crate) system_prompt: Option<String>,
    /// LLM provider (required)
    llm: Option<Arc<dyn LLMProvider>>,
    /// Tools to register on the executor (dynamic tool objects)
    tools: Vec<Arc<dyn DynTool>>,
    /// Names to look up at build time, in declaration order.
    tool_names: Vec<String>,
    /// Lookup backed by a shared registry, if supplied.
    tool_lookup: Option<Box<ToolLookup<'static>>>,
    /// Executor configuration (model, temperature, iterations, …)
    pub(crate) config: AgentExecutorConfig,
    /// Workspace directory for sessions and context files.
    /// Defaults to `.mofa` inside the current working directory.
    workspace: Option<PathBuf>,
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentBuilder {
    /// Create a new builder with default values.
    pub fn new() -> Self {
        Self {
            name: "agent".to_string(),
            description: None,
            system_prompt: None,
            llm: None,
            tools: Vec::new(),
            tool_names: Vec::new(),
            tool_lookup: None,
            config: AgentExecutorConfig::default(),
            workspace: None,
        }
    }

    /// Set the agent display name.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    /// Set a human-readable description for the agent.
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    /// Set an inline system prompt.
    ///
    /// When provided this overrides the workspace-based bootstrap files so the
    /// agent does not need a populated workspace directory to produce a system
    /// prompt.
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Set the LLM provider. **Required** — `build()` returns an error if omitted.
    pub fn llm(mut self, llm: Arc<dyn LLMProvider>) -> Self {
        self.llm = Some(llm);
        self
    }

    /// Register a tool on the resulting executor.
    ///
    /// Explicit tools are registered after named tools. If names overlap,
    /// the last explicit tool wins, regardless of builder call order.
    pub fn with_tool<T>(mut self, tool: T) -> Self
    where
        T: Tool<serde_json::Value, serde_json::Value> + Send + Sync + 'static,
    {
        self.tools.push(tool.into_dynamic());
        self
    }

    /// Append a tool name to resolve at build time. See [`tool_names`](Self::tool_names).
    pub fn tool_name(mut self, name: impl Into<String>) -> Self {
        self.tool_names.push(name.into());
        self
    }

    /// Append tool names to resolve in the registry at build time.
    ///
    /// Each distinct name is looked up once, in declaration order. Every name
    /// must resolve, even if [`with_tool`](Self::with_tool) overrides it.
    pub fn tool_names(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tool_names.extend(names.into_iter().map(Into::into));
        self
    }

    /// Set the shared registry used by [`build`](Self::build) for named tools.
    /// Only the requested tools are registered on the executor.
    pub fn tool_registry<R: ToolRegistry + ?Sized + 'static>(mut self, registry: Arc<R>) -> Self {
        self.tool_lookup = Some(Box::new(move |name| registry.get(name)));
        self
    }

    /// Set the workspace directory for sessions and context files.
    ///
    /// Defaults to `.mofa` inside the current working directory when omitted.
    pub fn workspace(mut self, path: impl AsRef<Path>) -> Self {
        self.workspace = Some(path.as_ref().to_path_buf());
        self
    }

    /// Set the default LLM model identifier (e.g. `"gpt-4o"`).
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.config.default_model = Some(model.into());
        self
    }

    /// Set the maximum number of tool-call iterations per message.
    pub fn max_iterations(mut self, n: usize) -> Self {
        self.config.max_iterations = n;
        self
    }

    /// Set the LLM sampling temperature.
    pub fn temperature(mut self, temp: f32) -> Self {
        self.config.temperature = Some(temp);
        self
    }

    /// Set the maximum number of tokens for LLM responses.
    pub fn max_tokens(mut self, tokens: u32) -> Self {
        self.config.max_tokens = Some(tokens);
        self
    }

    /// Build the [`AgentExecutor`].
    ///
    /// # Errors
    ///
    /// Returns [`AgentError::ConfigError`] if the LLM provider is missing or
    /// named tools cannot be resolved. No registry is needed without names.
    /// Returns [`AgentError::IoError`] if the workspace directory cannot be created.
    pub async fn build(self) -> AgentResult<AgentExecutor> {
        self.build_inner(None).await
    }

    /// Build using a borrowed registry in place of any shared registry.
    ///
    /// The executor keeps the resolved tools and does not borrow the registry.
    /// Errors are the same as for [`build`](Self::build).
    pub async fn build_with_registry<R: ToolRegistry + ?Sized>(
        self,
        registry: &R,
    ) -> AgentResult<AgentExecutor> {
        self.build_inner(Some(&|name| registry.get(name))).await
    }

    fn resolve_tools(&self, lookup: Option<&ToolLookup<'_>>) -> AgentResult<Vec<Arc<dyn DynTool>>> {
        let mut seen = HashSet::new();
        let mut resolved = Vec::new();
        let mut missing = Vec::new();
        for name in &self.tool_names {
            if !seen.insert(name) {
                continue;
            }
            match lookup.and_then(|get| get(name)) {
                Some(tool) => resolved.push(tool),
                None => missing.push(name.as_str()),
            }
        }

        if !missing.is_empty() {
            let reason = if lookup.is_some() {
                "Unknown tools"
            } else {
                "No tool registry supplied for named tools"
            };
            return Err(AgentError::ConfigError(format!(
                "{reason}: {}",
                missing.join(", ")
            )));
        }
        Ok(resolved)
    }

    async fn build_inner(self, lookup: Option<&ToolLookup<'_>>) -> AgentResult<AgentExecutor> {
        let resolved = self.resolve_tools(lookup.or(self.tool_lookup.as_deref()))?;
        let llm = self.llm.ok_or_else(|| {
            AgentError::ConfigError(
                "AgentBuilder requires an LLM provider; call .llm() before .build()".to_string(),
            )
        })?;

        let workspace = match self.workspace {
            Some(ws) => ws,
            None => std::env::current_dir()
                .map_err(|e| {
                    AgentError::IoError(format!("Cannot determine current directory: {}", e))
                })?
                .join(".mofa"),
        };

        tokio::fs::create_dir_all(&workspace).await.map_err(|e| {
            AgentError::IoError(format!("Failed to create workspace directory: {}", e))
        })?;

        let executor = AgentExecutor::with_config(llm, &workspace, self.config).await?;

        // Inject inline system prompt if provided so the agent works without
        // any workspace bootstrap files.
        if let Some(prompt) = self.system_prompt {
            executor.context().write().await.set_inline_prompt(prompt);
        }

        for tool in resolved.into_iter().chain(self.tools) {
            executor.register_tool(tool).await?;
        }

        Ok(executor)
    }
}

// ============================================================================
// AgentProfile
// ============================================================================

/// TOML/YAML-serializable static configuration for an agent.
///
/// Load a profile at startup and use [`to_builder`](Self::to_builder) to supply
/// the runtime LLM provider, an optional workspace, and a [`ToolRegistry`] when
/// the profile names tools.
///
/// # File format
///
/// TOML example:
/// ```toml
/// name = "analyst"
/// system_prompt = "You are a financial analyst."
/// model = "gpt-4o"
/// tool_names = ["http_request", "file_read"]
/// max_iterations = 5
/// temperature = 0.3
/// max_tokens = 2048
/// ```
///
/// YAML example:
/// ```yaml
/// name: researcher
/// system_prompt: "You are a research assistant."
/// model: gpt-4o-mini
/// tool_names:
///   - http_request
///   - file_read
/// max_iterations: 8
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentProfile {
    /// Agent display name
    pub name: String,
    /// Human-readable description
    pub description: Option<String>,
    /// Inline system prompt
    pub system_prompt: Option<String>,
    /// LLM model identifier (e.g. `"gpt-4o"`)
    pub model: Option<String>,
    /// Tools to resolve at build time. Omit or leave empty to build without a registry.
    #[serde(default)]
    pub tool_names: Vec<String>,
    /// Maximum tool-call iterations per message
    pub max_iterations: Option<usize>,
    /// LLM sampling temperature
    pub temperature: Option<f32>,
    /// Maximum tokens for LLM responses
    pub max_tokens: Option<u32>,
}

impl AgentProfile {
    /// Parse a profile from TOML text.
    pub fn from_toml(content: &str) -> AgentResult<Self> {
        toml::from_str(content).map_err(|e| {
            AgentError::SerializationError(format!("Failed to parse TOML profile: {}", e))
        })
    }

    /// Parse a profile from YAML text.
    pub fn from_yaml(content: &str) -> AgentResult<Self> {
        serde_yaml::from_str(content).map_err(|e| {
            AgentError::SerializationError(format!("Failed to parse YAML profile: {}", e))
        })
    }

    /// Load a profile from a `.toml`, `.yaml`, or `.yml` file.
    pub async fn from_file(path: impl AsRef<Path>) -> AgentResult<Self> {
        let path = path.as_ref();
        let content = tokio::fs::read_to_string(path).await.map_err(|e| {
            AgentError::IoError(format!("Failed to read profile file {:?}: {}", path, e))
        })?;

        match path.extension().and_then(|s| s.to_str()) {
            Some("toml") => Self::from_toml(&content),
            Some("yaml") | Some("yml") => Self::from_yaml(&content),
            ext => Err(AgentError::ConfigError(format!(
                "Unsupported profile format: {:?}. Use .toml or .yaml",
                ext
            ))),
        }
    }

    /// Convert this profile to an [`AgentBuilder`].
    ///
    /// Set [`AgentBuilder::llm`] on the returned builder. For non-empty
    /// [`tool_names`](Self::tool_names), use [`AgentBuilder::build_with_registry`]
    /// or set [`AgentBuilder::tool_registry`] before calling [`AgentBuilder::build`].
    pub fn to_builder(&self) -> AgentBuilder {
        let mut builder = AgentBuilder::new()
            .name(&self.name)
            .tool_names(&self.tool_names);

        if let Some(ref desc) = self.description {
            builder = builder.description(desc);
        }
        if let Some(ref prompt) = self.system_prompt {
            builder = builder.system_prompt(prompt);
        }
        if let Some(ref model) = self.model {
            builder = builder.model(model);
        }
        if let Some(n) = self.max_iterations {
            builder = builder.max_iterations(n);
        }
        if let Some(t) = self.temperature {
            builder = builder.temperature(t);
        }
        if let Some(tok) = self.max_tokens {
            builder = builder.max_tokens(tok);
        }

        builder
    }
}

// ============================================================================
// AgentRegistry
// ============================================================================

/// Runtime registry mapping names to running [`AgentExecutor`] instances.
///
/// Orchestrators use the registry to route tasks to agents by name without
/// holding direct references to specific agent instances.  This decouples the
/// orchestration logic from the agent construction details.
pub struct AgentRegistry {
    agents: HashMap<String, AgentExecutor>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            agents: HashMap::new(),
        }
    }

    /// Register a named agent.
    ///
    /// Overwrites any existing agent registered under the same name.
    pub fn register(&mut self, name: impl Into<String>, agent: AgentExecutor) {
        self.agents.insert(name.into(), agent);
    }

    /// Look up an agent by name (immutable).
    pub fn get(&self, name: &str) -> Option<&AgentExecutor> {
        self.agents.get(name)
    }

    /// Look up an agent by name (mutable) for calling `process_message`.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut AgentExecutor> {
        self.agents.get_mut(name)
    }

    /// List all registered agent names.
    pub fn list(&self) -> Vec<&str> {
        self.agents.keys().map(|s| s.as_str()).collect()
    }

    /// Remove and return a named agent.
    pub fn remove(&mut self, name: &str) -> Option<AgentExecutor> {
        self.agents.remove(name)
    }

    /// Return the number of registered agents.
    pub fn len(&self) -> usize {
        self.agents.len()
    }

    /// Return `true` if the registry contains no agents.
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::{
        ChatCompletionRequest, ChatCompletionResponse, ClosureTool, EchoTool, JsonParseTool,
        SimpleToolRegistry, ToolResult, as_tool,
    };

    struct MockProvider;

    #[async_trait::async_trait]
    impl LLMProvider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        async fn chat(
            &self,
            _request: ChatCompletionRequest,
        ) -> AgentResult<ChatCompletionResponse> {
            panic!("building an agent should not call the LLM")
        }
    }

    #[test]
    fn test_agent_profile_from_toml() {
        let toml = r#"
name = "analyst"
system_prompt = "You are a financial analyst."
model = "gpt-4o"
tool_names = ["http", "file_read"]
max_iterations = 5
temperature = 0.3
max_tokens = 2048
"#;
        let profile = AgentProfile::from_toml(toml).unwrap();
        assert_eq!(profile.name, "analyst");
        assert_eq!(profile.model.as_deref(), Some("gpt-4o"));
        assert_eq!(profile.tool_names, vec!["http", "file_read"]);
        assert_eq!(profile.max_iterations, Some(5));
        assert_eq!(profile.temperature, Some(0.3));
        assert_eq!(profile.max_tokens, Some(2048));
    }

    #[test]
    fn test_agent_profile_from_yaml() {
        let yaml = "
name: researcher
system_prompt: \"You are a research assistant.\"
model: gpt-4o-mini
tool_names:
  - http
  - file_read
max_iterations: 8
";
        let profile = AgentProfile::from_yaml(yaml).unwrap();
        assert_eq!(profile.name, "researcher");
        assert_eq!(profile.model.as_deref(), Some("gpt-4o-mini"));
        assert_eq!(profile.max_iterations, Some(8));
        assert_eq!(profile.tool_names, vec!["http", "file_read"]);
    }

    #[test]
    fn test_profile_to_builder_propagates_fields() {
        let profile = AgentProfile {
            name: "coder".to_string(),
            description: None,
            system_prompt: Some("You write Rust.".to_string()),
            model: Some("gpt-4o".to_string()),
            tool_names: vec!["echo".to_string(), "json_parse".to_string()],
            max_iterations: Some(3),
            temperature: Some(0.1),
            max_tokens: None,
        };
        let builder = profile.to_builder();
        assert_eq!(builder.name, "coder");
        assert_eq!(builder.tool_names, profile.tool_names);
        assert_eq!(builder.system_prompt.as_deref(), Some("You write Rust."));
        assert_eq!(builder.config.default_model.as_deref(), Some("gpt-4o"));
        assert_eq!(builder.config.max_iterations, 3);
        assert_eq!(builder.config.temperature, Some(0.1));
    }

    #[test]
    fn test_profile_to_builder_preserves_defaults_when_fields_absent() {
        let profile = AgentProfile {
            name: "minimal".to_string(),
            description: None,
            system_prompt: None,
            model: None,
            tool_names: vec![],
            max_iterations: None,
            temperature: None,
            max_tokens: None,
        };
        let builder = profile.to_builder();
        assert_eq!(builder.name, "minimal");
        assert!(builder.system_prompt.is_none());
        assert!(builder.config.default_model.is_none());
        // Default max_iterations should be preserved
        assert_eq!(
            builder.config.max_iterations,
            AgentExecutorConfig::default().max_iterations
        );
    }

    #[test]
    fn test_registry_empty_state() {
        let registry = AgentRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
        assert!(registry.list().is_empty());
        assert!(registry.get("anything").is_none());
    }

    #[tokio::test]
    async fn test_builder_fails_without_llm() {
        let result = AgentBuilder::new().build().await;
        assert!(result.is_err(), "expected Err when no LLM is set");
        if let Err(e) = result {
            assert!(
                matches!(e, AgentError::ConfigError(_)),
                "expected ConfigError, got {:?}",
                e
            );
        }
    }

    #[tokio::test]
    async fn toml_profile_selects_tools_from_borrowed_registry() {
        let dir = tempfile::tempdir().unwrap();
        let profile = AgentProfile::from_toml("name = 'coder'\ntool_names = ['echo']").unwrap();
        let mut registry = SimpleToolRegistry::new();
        let echo = EchoTool.into_dynamic();
        registry.register(echo.clone()).unwrap();
        registry.register(as_tool(JsonParseTool)).unwrap();

        let agent = profile
            .to_builder()
            .llm(Arc::new(MockProvider))
            .workspace(dir.path())
            .build_with_registry(&registry)
            .await
            .unwrap();

        let tools = agent.tools().read().await;
        assert_eq!(tools.list_names(), ["echo"]);
        assert!(Arc::ptr_eq(&tools.get("echo").unwrap(), &echo));
    }

    #[tokio::test]
    async fn yaml_profile_resolves_tools_from_shared_registry() {
        let dir = tempfile::tempdir().unwrap();
        let profile = AgentProfile::from_yaml("name: analyst\ntool_names: [json_parse]").unwrap();
        let mut registry = crate::agent::tools::ToolRegistry::new();
        registry.register(as_tool(JsonParseTool)).unwrap();
        registry.register(EchoTool.into_dynamic()).unwrap();

        let agent = profile
            .to_builder()
            .llm(Arc::new(MockProvider))
            .workspace(dir.path())
            .tool_registry(Arc::new(registry))
            .tool_name("echo")
            .build()
            .await
            .unwrap();

        let mut names = agent.tools().read().await.list_names();
        names.sort();
        assert_eq!(names, ["echo", "json_parse"]);
    }

    #[tokio::test]
    async fn empty_profile_tools_need_no_registry() {
        let dir = tempfile::tempdir().unwrap();
        let profile = AgentProfile::from_toml("name = 'minimal'").unwrap();
        let agent = profile
            .to_builder()
            .llm(Arc::new(MockProvider))
            .workspace(dir.path())
            .build()
            .await
            .unwrap();

        assert!(agent.tools().read().await.list_names().is_empty());
    }

    #[tokio::test]
    async fn missing_registry_lists_distinct_names_before_creating_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("missing-registry");
        let result = AgentBuilder::new()
            .llm(Arc::new(MockProvider))
            .workspace(&workspace)
            .tool_names(["json_parse", "echo", "json_parse"])
            .with_tool(EchoTool)
            .build()
            .await;

        let Err(AgentError::ConfigError(message)) = result else {
            panic!("expected a configuration error for the missing registry");
        };
        assert!(message.contains("registry"));
        assert!(message.ends_with("json_parse, echo"));
        assert!(!workspace.exists());
    }

    #[tokio::test]
    async fn unknown_tools_are_reported_together_before_creating_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("unknown-tools");
        let mut registry = SimpleToolRegistry::new();
        registry.register(EchoTool.into_dynamic()).unwrap();
        let result = AgentBuilder::new()
            .llm(Arc::new(MockProvider))
            .workspace(&workspace)
            .tool_names(["missing_b", "echo", "missing_a", "missing_b"])
            .build_with_registry(&registry)
            .await;

        let Err(AgentError::ConfigError(message)) = result else {
            panic!("expected a configuration error for unknown tools");
        };
        assert!(message.ends_with("missing_b, missing_a"));
        assert!(!message.contains("echo"));
        assert!(!workspace.exists());
    }

    #[tokio::test]
    async fn explicit_tools_override_repeated_names_in_borrowed_registry() {
        let dir = tempfile::tempdir().unwrap();
        let mut registry = SimpleToolRegistry::new();
        registry.register(EchoTool.into_dynamic()).unwrap();
        let agent = AgentBuilder::new()
            .llm(Arc::new(MockProvider))
            .workspace(dir.path())
            .with_tool(ClosureTool::new("echo", "explicit echo", |_| {
                ToolResult::success_text("explicit")
            }))
            .tool_name("echo")
            .tool_names(["echo"])
            .tool_registry(Arc::new(SimpleToolRegistry::new()))
            .build_with_registry(&registry)
            .await
            .unwrap();

        let tools = agent.tools().read().await;
        assert_eq!(tools.list_names(), ["echo"]);
        assert_eq!(tools.get("echo").unwrap().description(), "explicit echo");
    }

    #[tokio::test]
    async fn test_builder_profile_roundtrip_toml() {
        let toml = r#"
name = "echo"
system_prompt = "Repeat everything."
model = "gpt-4o"
max_iterations = 2
temperature = 0.0
"#;
        let profile = AgentProfile::from_toml(toml).unwrap();
        let builder = profile.to_builder();
        // Verify fields survived the roundtrip without building (no LLM needed).
        assert_eq!(builder.name, "echo");
        assert_eq!(builder.system_prompt.as_deref(), Some("Repeat everything."));
        assert_eq!(builder.config.default_model.as_deref(), Some("gpt-4o"));
        assert_eq!(builder.config.max_iterations, 2);
        assert_eq!(builder.config.temperature, Some(0.0));
    }
}
