//! Workflow DSL Parser
//!
//! Parses YAML/TOML/JSON workflow definitions, validates them and builds the
//! classic [`WorkflowGraph`] used by the single-process workflow executor.
//! Durable multi-node execution uses the validated [`WorkflowDefinition`]
//! directly through the `workflow-runtime` feature.

use super::env::substitute_env_recursive;
use super::schema::*;
use super::{DslError, DslResult};
use crate::llm::LLMAgent;
use crate::workflow::graph::{EdgeConfig, WorkflowGraph};
use crate::workflow::node::{RetryPolicy as NodeRetryPolicy, WorkflowNode};
use crate::workflow::state::WorkflowValue;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;

/// Workflow DSL parser
pub struct WorkflowDslParser;

impl WorkflowDslParser {
    /// Parse workflow definition from YAML string
    pub fn from_yaml(content: &str) -> DslResult<WorkflowDefinition> {
        let value: serde_yaml::Value = serde_yaml::from_str(content)?;
        let json_value: serde_json::Value = serde_json::to_value(&value)?;
        let substituted = substitute_env_recursive(&json_value);
        let definition: WorkflowDefinition = serde_json::from_value(substituted)?;
        Self::validate(&definition)?;
        Ok(definition)
    }

    /// Parse workflow definition from TOML string
    pub fn from_toml(content: &str) -> DslResult<WorkflowDefinition> {
        let value: toml::Value = toml::from_str(content)?;
        let json_value: serde_json::Value = serde_json::to_value(&value)
            .map_err(|e| DslError::Validation(format!("TOML to JSON conversion error: {}", e)))?;
        let substituted = substitute_env_recursive(&json_value);
        let definition: WorkflowDefinition = serde_json::from_value(substituted)?;
        Self::validate(&definition)?;
        Ok(definition)
    }

    /// Parse workflow definition from JSON string
    pub fn from_json(content: &str) -> DslResult<WorkflowDefinition> {
        let value: serde_json::Value = serde_json::from_str(content)?;
        let substituted = substitute_env_recursive(&value);
        let definition: WorkflowDefinition = serde_json::from_value(substituted)?;
        Self::validate(&definition)?;
        Ok(definition)
    }

    /// Parse a definition document using an explicit format (`yaml`, `toml`,
    /// `json`). When `format` is `None` the format is detected.
    pub fn parse_document(content: &str, format: Option<&str>) -> DslResult<WorkflowDefinition> {
        match format.map(|f| f.trim().to_ascii_lowercase()).as_deref() {
            Some("yaml") | Some("yml") => Self::from_yaml(content),
            Some("toml") => Self::from_toml(content),
            Some("json") => Self::from_json(content),
            Some(other) => Err(DslError::Validation(format!(
                "Unsupported workflow definition format: {other}"
            ))),
            None => Self::from_json(content)
                .or_else(|_| Self::from_yaml(content))
                .or_else(|_| Self::from_toml(content)),
        }
    }

    /// Parse workflow definition from file (auto-detect format)
    pub fn from_file(path: impl AsRef<Path>) -> DslResult<WorkflowDefinition> {
        let path = path.as_ref();
        let content = fs::read_to_string(path)?;

        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .ok_or_else(|| DslError::Validation("No file extension".to_string()))?;

        match extension.to_lowercase().as_str() {
            "yaml" | "yml" => Self::from_yaml(&content),
            "toml" => Self::from_toml(&content),
            "json" => Self::from_json(&content),
            _ => Err(DslError::Validation(format!(
                "Unsupported file extension: {}",
                extension
            ))),
        }
    }

    /// Validate a workflow definition without building a graph.
    pub fn validate(definition: &WorkflowDefinition) -> DslResult<()> {
        validate_definition(definition)
    }

    /// Build a workflow graph from definition.
    ///
    /// This method requires a registry of pre-built `LLMAgent` instances for
    /// `llm_agent` nodes that reference agents by ID. Executors that are only
    /// available in the durable runtime (`function`, `http`, `script`, `sql`)
    /// are accepted by the parser and represented as task nodes which return a
    /// descriptive error if executed through the classic in-process executor.
    pub async fn build_with_agents(
        definition: WorkflowDefinition,
        agent_registry: &HashMap<String, Arc<LLMAgent>>,
    ) -> DslResult<WorkflowGraph> {
        Self::validate(&definition)?;

        let mut graph = WorkflowGraph::new(&definition.metadata.id, &definition.metadata.name)
            .with_description(&definition.metadata.description);
        for node_def in definition.nodes {
            let node = build_node(node_def, agent_registry)?;
            graph.add_node(node);
        }
        for edge in definition.edges {
            let mut edge_config = match edge.edge_type.as_deref() {
                Some("error") | Some("compensation") => EdgeConfig::error(&edge.from, &edge.to),
                Some("default") => EdgeConfig::default_edge(&edge.from, &edge.to),
                Some("conditional") => EdgeConfig::conditional(
                    &edge.from,
                    &edge.to,
                    edge.condition.as_deref().unwrap_or("true"),
                ),
                _ if edge.condition.is_some() => EdgeConfig::conditional(
                    &edge.from,
                    &edge.to,
                    edge.condition.as_deref().unwrap_or("true"),
                ),
                _ => EdgeConfig::new(&edge.from, &edge.to),
            };
            if let Some(label) = edge.label {
                edge_config = edge_config.with_label(&label);
            }
            graph.add_edge(edge_config);
        }

        Ok(graph)
    }
}

fn build_node(
    node_def: NodeDefinition,
    agent_registry: &HashMap<String, Arc<LLMAgent>>,
) -> DslResult<WorkflowNode> {
    let (node, node_cfg, timeout_ms) = match node_def {
        NodeDefinition::Start { id, .. } => (WorkflowNode::start(&id), None, None),
        NodeDefinition::End { id, .. } => (WorkflowNode::end(&id), None, None),
        NodeDefinition::Task {
            id,
            name,
            executor,
            config,
        } => {
            let node = match executor {
                TaskExecutorDef::None => {
                    WorkflowNode::task(&id, &name, |_ctx, input| async move { Ok(input) })
                }
                other => unsupported_task_node(&id, &name, &other),
            };
            (node, Some(config), None)
        }
        NodeDefinition::LlmAgent {
            id,
            name,
            agent,
            prompt_template,
            config,
        } => {
            let llm_agent = match agent {
                AgentRef::Registry { agent_id } => agent_registry
                    .get(agent_id.as_str())
                    .ok_or_else(|| DslError::AgentNotFound(agent_id.clone()))?
                    .clone(),
                AgentRef::Inline(_) => {
                    return Err(DslError::Build(
                        "Inline agent configuration requires a provider. Use agent registry instead."
                            .to_string(),
                    ));
                }
            };
            let node = if let Some(template) = prompt_template {
                WorkflowNode::llm_agent_with_template(&id, &name, llm_agent, template)
            } else {
                WorkflowNode::llm_agent(&id, &name, llm_agent)
            };
            (node, Some(config), None)
        }
        NodeDefinition::Condition {
            id,
            name,
            condition,
            config,
        } => {
            let expr = match condition {
                ConditionDef::Expression { expr } => expr,
                ConditionDef::Value {
                    field,
                    operator,
                    value,
                } => format!(
                    "{} {} {}",
                    field,
                    operator,
                    serde_json::to_string(&value).unwrap_or_default()
                ),
            };
            let node = WorkflowNode::condition(&id, &name, move |_ctx, input| {
                let expr = expr.clone();
                async move { eval_classic_condition(&expr, &input) }
            });
            (node, Some(config), None)
        }
        NodeDefinition::Parallel { id, name, config } => {
            let node = WorkflowNode::parallel(&id, &name, Vec::new());
            (node, Some(config), None)
        }
        NodeDefinition::Join {
            id,
            name,
            wait_for,
            config,
        } => {
            let refs: Vec<&str> = wait_for.iter().map(String::as_str).collect();
            let node = WorkflowNode::join(&id, &name, refs);
            (node, Some(config), None)
        }
        NodeDefinition::Loop {
            id,
            name,
            body,
            condition,
            max_iterations,
            config,
        } => {
            let body_error = match &body {
                TaskExecutorDef::None => String::new(),
                other => unsupported_message(other),
            };
            let cond_expr = match condition {
                LoopConditionDef::While { expr } | LoopConditionDef::Until { expr } => expr,
                LoopConditionDef::Count { .. } => String::new(),
            };
            let node = WorkflowNode::loop_node(
                &id,
                &name,
                move |_ctx, input| {
                    let message = body_error.clone();
                    async move {
                        if message.is_empty() {
                            Ok(input)
                        } else {
                            Err(message)
                        }
                    }
                },
                move |_ctx, input| {
                    let expr = cond_expr.clone();
                    async move { eval_classic_condition(&expr, &input) }
                },
                max_iterations,
            );
            (node, Some(config), None)
        }
        NodeDefinition::Transform {
            id,
            name,
            transform,
            config,
        } => {
            let template = match transform {
                TransformDef::Template { template } => Some(template),
                TransformDef::Expression { expr } => Some(format!("{{{{ {expr} }}}}")),
                TransformDef::MapReduce { .. } => None,
            };
            let node = WorkflowNode::transform(&id, &name, move |inputs| {
                let template = template.clone();
                async move {
                    match template {
                        Some(template) => {
                            WorkflowValue::String(render_classic_template(&template, &inputs))
                        }
                        None => inputs
                            .get("input")
                            .cloned()
                            .or_else(|| inputs.values().next().cloned())
                            .unwrap_or(WorkflowValue::Null),
                    }
                }
            });
            (node, Some(config), None)
        }
        NodeDefinition::SubWorkflow {
            id,
            name,
            workflow_id,
            config,
        } => (
            WorkflowNode::sub_workflow(&id, &name, &workflow_id),
            Some(config),
            None,
        ),
        NodeDefinition::Wait {
            id,
            name,
            event_type,
            config,
        } => (
            WorkflowNode::wait(&id, &name, &event_type),
            Some(config),
            None,
        ),
    };

    let mut node = node;
    if let Some(cfg) = node_cfg {
        if let Some(policy) = cfg.retry_policy {
            node = node.with_retry(NodeRetryPolicy {
                max_retries: policy.max_retries,
                retry_delay_ms: policy.retry_delay_ms,
                exponential_backoff: policy.exponential_backoff,
                max_delay_ms: policy.max_delay_ms,
            });
        }
        if let Some(timeout) = timeout_ms.or(cfg.timeout_ms) {
            node = node.with_timeout(timeout);
        }
    }
    Ok(node)
}

fn unsupported_message(executor: &TaskExecutorDef) -> String {
    match executor {
        TaskExecutorDef::Function { function } => {
            format!("function task '{function}' requires the durable workflow runtime")
        }
        TaskExecutorDef::Http { .. } => {
            "HTTP task requires the durable workflow runtime".to_string()
        }
        TaskExecutorDef::Script { .. } => {
            "script task requires the durable workflow runtime".to_string()
        }
        TaskExecutorDef::Sql { .. } => "SQL task requires the durable workflow runtime".to_string(),
        TaskExecutorDef::Tool { .. } => {
            "tool task requires the durable workflow runtime".to_string()
        }
        TaskExecutorDef::None => String::new(),
    }
}

fn unsupported_task_node(id: &str, name: &str, executor: &TaskExecutorDef) -> WorkflowNode {
    let message = unsupported_message(executor);
    WorkflowNode::task(id, name, move |_ctx, input| {
        let message = message.clone();
        async move {
            if message.is_empty() {
                Ok(input)
            } else {
                Err(message)
            }
        }
    })
}

fn render_classic_template(template: &str, inputs: &HashMap<String, WorkflowValue>) -> String {
    let mut rendered = template.to_string();
    let first = inputs.get("input").or_else(|| inputs.values().next());
    if let Some(value) = first {
        let text = match value {
            WorkflowValue::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        rendered = rendered
            .replace("{{ input }}", &text)
            .replace("{{input}}", &text);
    }
    for (key, value) in inputs {
        let text = match value {
            WorkflowValue::String(s) => s.clone(),
            other => serde_json::to_string(other).unwrap_or_default(),
        };
        rendered = rendered
            .replace(&format!("{{{{ {key} }}}}"), &text)
            .replace(&format!("{{{{{key}}}}}"), &text);
    }
    rendered
}

fn eval_classic_condition(expr: &str, input: &WorkflowValue) -> bool {
    let trimmed = expr.trim();
    match trimmed {
        "" | "true" => true,
        "false" | "0" | "null" => false,
        _ => match input {
            WorkflowValue::Bool(value) => *value,
            WorkflowValue::Null => false,
            WorkflowValue::String(s) => !s.is_empty(),
            _ => true,
        },
    }
}

fn validate_definition(definition: &WorkflowDefinition) -> DslResult<()> {
    if definition.metadata.id.trim().is_empty() {
        return Err(DslError::Validation(
            "Workflow metadata.id must not be empty".to_string(),
        ));
    }
    if definition.metadata.name.trim().is_empty() {
        return Err(DslError::Validation(
            "Workflow metadata.name must not be empty".to_string(),
        ));
    }
    if let Some(schema) = &definition.config.input_schema {
        validate_schema(schema, "workflow input_schema")?;
    }
    if let Some(schema) = &definition.config.output_schema {
        validate_schema(schema, "workflow output_schema")?;
    }

    let mut ids: HashSet<&str> = HashSet::new();
    let mut start_nodes = 0usize;
    let mut end_nodes = 0usize;
    for node in &definition.nodes {
        let id = node.id();
        if id.trim().is_empty() {
            return Err(DslError::Validation(
                "Node id must not be empty".to_string(),
            ));
        }
        if !ids.insert(id) {
            return Err(DslError::Validation(format!("Duplicate node id: {id}")));
        }
        match node {
            NodeDefinition::Start { .. } => start_nodes += 1,
            NodeDefinition::End { .. } => end_nodes += 1,
            NodeDefinition::Task { executor, .. } => {
                validate_executor(executor, id)?;
            }
            NodeDefinition::Loop {
                id,
                body,
                condition,
                ..
            } => {
                validate_executor(body, id)?;
                match condition {
                    LoopConditionDef::While { expr } | LoopConditionDef::Until { expr } => {
                        validate_expression(expr, &format!("loop node {id} condition"))?;
                    }
                    LoopConditionDef::Count { max } => {
                        if *max == 0 {
                            return Err(DslError::Validation(format!(
                                "loop node {id} max_iterations/count must be greater than zero"
                            )));
                        }
                    }
                }
            }
            NodeDefinition::Condition { id, condition, .. } => match condition {
                ConditionDef::Expression { expr } => {
                    validate_expression(expr, &format!("condition node {id}"))?;
                }
                ConditionDef::Value {
                    field, operator, ..
                } => {
                    if field.trim().is_empty() || operator.trim().is_empty() {
                        return Err(DslError::Validation(format!(
                            "condition node {id} requires a field and operator"
                        )));
                    }
                }
            },
            NodeDefinition::Transform { id, transform, .. } => match transform {
                TransformDef::Template { template } => {
                    validate_template(template, &format!("transform node {id}"))?;
                }
                TransformDef::Expression { expr } => {
                    validate_expression(expr, &format!("transform node {id}"))?;
                }
                TransformDef::MapReduce { map, reduce } => {
                    if let Some(expr) = map {
                        validate_expression(expr, &format!("transform node {id} map"))?;
                    }
                    if let Some(expr) = reduce {
                        validate_expression(expr, &format!("transform node {id} reduce"))?;
                    }
                }
            },
            NodeDefinition::SubWorkflow {
                id, workflow_id, ..
            } => {
                if workflow_id.trim().is_empty() {
                    return Err(DslError::Validation(format!(
                        "Sub-workflow node {id} requires workflow_id"
                    )));
                }
            }
            NodeDefinition::Wait { id, event_type, .. } => {
                if event_type.trim().is_empty() {
                    return Err(DslError::Validation(format!(
                        "Wait node {id} requires event_type"
                    )));
                }
            }
            NodeDefinition::LlmAgent { id, agent, .. } => match agent {
                AgentRef::Registry { agent_id } => {
                    if agent_id.trim().is_empty() {
                        return Err(DslError::Validation(format!(
                            "Agent node {id} has an empty agent_id"
                        )));
                    }
                    if !definition.agents.contains_key(agent_id) {
                        return Err(DslError::AgentNotFound(agent_id.clone()));
                    }
                }
                AgentRef::Inline(config) => {
                    if config.model.trim().is_empty() {
                        return Err(DslError::Validation(format!(
                            "Inline agent on node {id} requires a model"
                        )));
                    }
                }
            },
            _ => {}
        }

        let cfg = node_config(node);
        if let Some(schema) = &cfg.input_schema {
            validate_schema(schema, &format!("node {id} input_schema"))?;
        }
        if let Some(schema) = &cfg.output_schema {
            validate_schema(schema, &format!("node {id} output_schema"))?;
        }
        if let Some(target) = cfg.on_error.as_deref() {
            if target.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Node {id} on_error must not be empty"
                )));
            }
            if target.trim() == id {
                return Err(DslError::Validation(format!(
                    "Node {id} on_error cannot reference itself"
                )));
            }
        }
    }

    if start_nodes == 0 {
        return Err(DslError::Validation(
            "Workflow must have a start node".to_string(),
        ));
    }
    if end_nodes == 0 {
        return Err(DslError::Validation(
            "Workflow must have an end node".to_string(),
        ));
    }

    for edge in &definition.edges {
        if !ids.contains(edge.from.as_str()) || !ids.contains(edge.to.as_str()) {
            return Err(DslError::InvalidEdge {
                from: edge.from.clone(),
                to: edge.to.clone(),
            });
        }
        if let Some(edge_type) = edge.edge_type.as_deref()
            && !matches!(
                edge_type,
                "normal" | "conditional" | "error" | "compensation" | "default"
            )
        {
            return Err(DslError::Validation(format!(
                "Unknown edge_type '{edge_type}' on edge {} -> {}",
                edge.from, edge.to
            )));
        }
        if let Some(condition) = edge.condition.as_deref() {
            validate_expression(
                condition,
                &format!("edge {} -> {} condition", edge.from, edge.to),
            )?;
        }
    }

    for node in &definition.nodes {
        let id = node.id();
        if let Some(target) = node_config(node).on_error.as_deref()
            && !ids.contains(target.trim())
        {
            return Err(DslError::Validation(format!(
                "Node {id} on_error references unknown node '{target}'"
            )));
        }
        if let NodeDefinition::Join { wait_for, .. } = node {
            for target in wait_for {
                if !ids.contains(target.as_str()) {
                    return Err(DslError::Validation(format!(
                        "Join node {id} wait_for references unknown node '{target}'"
                    )));
                }
            }
        }
    }

    Ok(())
}

fn validate_executor(executor: &TaskExecutorDef, node_id: &str) -> DslResult<()> {
    match executor {
        TaskExecutorDef::Function { function } => {
            if function.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} function name must not be empty"
                )));
            }
        }
        TaskExecutorDef::Http {
            url,
            headers,
            body,
            method,
            ..
        } => {
            if url.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} HTTP url must not be empty"
                )));
            }
            validate_template(url, &format!("task node {node_id} HTTP url"))?;
            for (name, value) in headers {
                if name.trim().is_empty() {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} HTTP header name must not be empty"
                    )));
                }
                if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length")
                {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} must not override HTTP header '{name}'"
                    )));
                }
                validate_template(value, &format!("task node {node_id} HTTP header"))?;
            }
            if let Some(body) = body {
                validate_json_templates(body, &format!("task node {node_id} HTTP body"))?;
            }
            if let Some(method) = method {
                let normalized = method.trim().to_ascii_uppercase();
                if !matches!(
                    normalized.as_str(),
                    "GET" | "POST" | "PUT" | "PATCH" | "DELETE" | "HEAD" | "OPTIONS"
                ) {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} has unsupported HTTP method '{method}'"
                    )));
                }
            }
        }
        TaskExecutorDef::Script { script } => {
            if script.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} script must not be empty"
                )));
            }
            validate_expression(script, &format!("task node {node_id} script"))?;
        }
        TaskExecutorDef::Sql {
            data_source_id,
            query,
            params,
            mode,
            ..
        } => {
            if uuid::Uuid::parse_str(data_source_id.trim()).is_err() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} has invalid SQL data_source_id '{data_source_id}'"
                )));
            }
            if query.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} SQL query must not be empty"
                )));
            }
            validate_template(query, &format!("task node {node_id} SQL query"))?;
            for (index, param) in params.iter().enumerate() {
                validate_json_templates(param, &format!("task node {node_id} SQL param {index}"))?;
            }
            if let Some(SqlTaskMode::Write) = mode {
                let trimmed = query.trim_start().to_ascii_uppercase();
                if trimmed.starts_with("SELECT") || trimmed.starts_with("WITH") {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} uses write mode with a read-only SQL query"
                    )));
                }
            }
        }
        TaskExecutorDef::Tool {
            tool_name,
            arguments,
            permissions,
            timeout_ms,
            outbox_topic,
            ..
        } => {
            if tool_name.trim().is_empty() {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} tool name must not be empty"
                )));
            }
            validate_json_templates(arguments, &format!("task node {node_id} tool arguments"))?;
            for (index, permission) in permissions.iter().enumerate() {
                if permission.trim().is_empty() {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} tool permission {index} must not be empty"
                    )));
                }
                if permission.contains("secrets.") {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} tool permission must not reference secrets"
                    )));
                }
            }
            if matches!(timeout_ms, Some(0)) {
                return Err(DslError::Validation(format!(
                    "Task node {node_id} tool timeout_ms must be greater than zero"
                )));
            }
            if let Some(topic) = outbox_topic {
                if topic.trim().is_empty() {
                    return Err(DslError::Validation(format!(
                        "Task node {node_id} tool outbox_topic must not be empty"
                    )));
                }
                validate_template(topic, &format!("task node {node_id} tool outbox_topic"))?;
            }
        }
        TaskExecutorDef::None => {}
    }
    Ok(())
}

fn validate_schema(schema: &serde_json::Value, label: &str) -> DslResult<()> {
    if !schema.is_object() {
        return Err(DslError::Validation(format!(
            "{label} must be a JSON Schema object"
        )));
    }
    jsonschema::JSONSchema::compile(schema)
        .map(|_| ())
        .map_err(|e| DslError::Validation(format!("{label} is invalid: {e}")))
}

fn validate_template(template: &str, label: &str) -> DslResult<()> {
    if template.contains("secrets.") {
        return Err(DslError::Validation(format!(
            "{label} must not reference secrets at runtime"
        )));
    }
    let bytes = template.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'{' && bytes[i + 1] == b'{' {
            depth += 1;
            i += 2;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'}' && bytes[i + 1] == b'}' {
            if depth == 0 {
                return Err(DslError::Validation(format!(
                    "{label} has an unmatched '}}}}'"
                )));
            }
            depth -= 1;
            i += 2;
            continue;
        }
        i += 1;
    }
    if depth != 0 {
        return Err(DslError::Validation(format!(
            "{label} has an unclosed '{{{{' template expression"
        )));
    }
    Ok(())
}

fn validate_json_templates(value: &serde_json::Value, label: &str) -> DslResult<()> {
    match value {
        serde_json::Value::String(s) => validate_template(s, label),
        serde_json::Value::Array(items) => {
            for item in items {
                validate_json_templates(item, label)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                validate_template(key, label)?;
                validate_json_templates(item, label)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_expression(expr: &str, label: &str) -> DslResult<()> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return Err(DslError::Validation(format!(
            "{label} expression/script must not be empty"
        )));
    }
    if trimmed.contains("secrets.") {
        return Err(DslError::Validation(format!(
            "{label} must not reference secrets at runtime"
        )));
    }
    Ok(())
}

fn node_config(node: &NodeDefinition) -> &NodeConfigDef {
    match node {
        NodeDefinition::Start { .. } | NodeDefinition::End { .. } => static_empty_config(),
        NodeDefinition::Task { config, .. }
        | NodeDefinition::LlmAgent { config, .. }
        | NodeDefinition::Condition { config, .. }
        | NodeDefinition::Parallel { config, .. }
        | NodeDefinition::Join { config, .. }
        | NodeDefinition::Loop { config, .. }
        | NodeDefinition::Transform { config, .. }
        | NodeDefinition::SubWorkflow { config, .. }
        | NodeDefinition::Wait { config, .. } => config,
    }
}

fn static_empty_config() -> &'static NodeConfigDef {
    static EMPTY: std::sync::OnceLock<NodeConfigDef> = std::sync::OnceLock::new();
    EMPTY.get_or_init(NodeConfigDef::default)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mofa_kernel::agent::components::governance::ToolApprovalStatus;

    fn minimal_yaml(extra_nodes: &str, extra_edges: &str) -> String {
        format!(
            r#"
metadata:
  id: test_flow
  name: Test Flow
  version: "1.0.0"
nodes:
  - type: start
    id: start
{extra_nodes}
  - type: end
    id: end
edges:
  - from: start
    to: end
{extra_edges}
"#
        )
    }

    #[test]
    fn parses_existing_examples() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/workflow_dsl");
        let customer = WorkflowDslParser::from_file(root.join("customer_support.yaml")).unwrap();
        assert_eq!(customer.metadata.id, "customer_support");
        let parallel = WorkflowDslParser::from_file(root.join("parallel_agents.yaml")).unwrap();
        assert_eq!(parallel.metadata.id, "parallel_analysis");
        assert!(
            parallel
                .edges
                .iter()
                .any(|e| e.from == "format" && e.to == "end")
        );
    }

    #[test]
    fn parses_all_task_executors_and_validates() {
        let yaml = minimal_yaml(
            r#"
  - type: task
    id: fn
    name: Function
    executor_type: function
    function: compute
  - type: task
    id: http
    name: HTTP
    executor_type: http
    url: "https://example.com/{{ input.id }}"
    method: POST
    headers:
      X-Test: "{{ run.id }}"
    body:
      value: "{{ input.value }}"
  - type: task
    id: script
    name: Script
    executor_type: script
    script: "input.value + 1"
  - type: task
    id: sql
    name: SQL
    executor_type: sql
    data_source_id: "00000000-0000-0000-0000-000000000001"
    query: "SELECT * FROM t WHERE id = $1"
    mode: read
    params: ["{{ input.id }}"]
  - type: condition
    id: cond
    name: Condition
    condition:
      condition_type: expression
      expr: "input.value > 0"
  - type: transform
    id: transform
    name: Transform
    transform_type: template
    template: "value={{ input.value }}"
  - type: parallel
    id: fork
    name: Fork
  - type: join
    id: merge
    name: Merge
    wait_for: [fn, script]
  - type: loop
    id: retry
    name: Loop
    executor_type: none
    condition:
      condition_type: count
      max: 3
  - type: sub_workflow
    id: sub
    name: Sub
    workflow_id: child
  - type: wait
    id: wait
    name: Wait
    event_type: approval
"#,
            r#"
  - from: start
    to: fn
  - from: fn
    to: http
    edge_type: normal
  - from: http
    to: script
  - from: script
    to: sql
  - from: sql
    to: cond
  - from: cond
    to: transform
    condition: "input.value > 0"
  - from: transform
    to: fork
  - from: fork
    to: merge
  - from: merge
    to: retry
  - from: retry
    to: sub
  - from: sub
    to: wait
  - from: wait
    to: end
  - from: sql
    to: wait
    edge_type: error
"#,
        );
        let def = WorkflowDslParser::from_yaml(&yaml).unwrap();
        assert_eq!(def.nodes.len(), 13);
    }

    #[test]
    fn rejects_invalid_schemas_templates_and_edges() {
        let bad_schema = minimal_yaml(
            r#"
  - type: task
    id: check
    name: Check
    executor_type: none
    config:
      output_schema:
        type: not-a-real-type
"#,
            "  - from: check\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&bad_schema).is_err());

        let bad_template = minimal_yaml(
            r#"
  - type: transform
    id: transform
    name: Transform
    transform_type: template
    template: "{{ input.value "
"#,
            "  - from: transform\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&bad_template).is_err());

        let bad_edge = minimal_yaml("", "  - from: start\n    to: missing\n");
        assert!(matches!(
            WorkflowDslParser::from_yaml(&bad_edge),
            Err(DslError::InvalidEdge { .. })
        ));

        let secrets = minimal_yaml(
            r#"
  - type: transform
    id: transform
    name: Transform
    transform_type: template
    template: "{{ secrets.token }}"
"#,
            "  - from: transform\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&secrets).is_err());
    }

    #[test]
    fn parses_tool_executor_yaml_toml_and_loop() {
        let yaml = minimal_yaml(
            r#"
  - type: task
    id: lookup
    name: Lookup
    executor_type: tool
    tool_name: query_orders
    arguments:
      tenant: "{{ tenant.id }}"
      limit: 5
    permissions: [orders:read]
    approval: approved
    timeout_ms: 15000
    outbox_topic: "orders.audit"
  - type: task
    id: tool_alias
    name: Alias Tool
    executor_type: tool
    tool: charge_customer
    arguments: {}
  - type: loop
    id: poll
    name: Poll
    executor_type: tool
    tool_name: poll_status
    arguments:
      job: "{{ input.job }}"
    condition:
      condition_type: count
      max: 3
"#,
            r#"
  - from: lookup
    to: tool_alias
  - from: tool_alias
    to: poll
  - from: poll
    to: end
"#,
        );
        let def = WorkflowDslParser::from_yaml(&yaml).unwrap();
        assert_eq!(def.nodes.len(), 5);

        let mut task_count = 0usize;
        let mut loop_count = 0usize;
        for node in &def.nodes {
            match node {
                NodeDefinition::Task { id, executor, .. } if id == "lookup" => {
                    task_count += 1;
                    match executor {
                        TaskExecutorDef::Tool {
                            tool_name,
                            arguments,
                            permissions,
                            approval,
                            timeout_ms,
                            outbox_topic,
                        } => {
                            assert_eq!(tool_name, "query_orders");
                            assert_eq!(arguments["tenant"], "{{ tenant.id }}");
                            assert_eq!(arguments["limit"], 5);
                            assert_eq!(permissions, &vec!["orders:read".to_string()]);
                            assert_eq!(*approval, Some(ToolApprovalStatus::Approved));
                            assert_eq!(*timeout_ms, Some(15_000));
                            assert_eq!(outbox_topic.as_deref(), Some("orders.audit"));
                        }
                        other => panic!("unexpected executor: {other:?}"),
                    }
                }
                NodeDefinition::Task { id, executor, .. } if id == "tool_alias" => {
                    task_count += 1;
                    match executor {
                        TaskExecutorDef::Tool {
                            tool_name,
                            arguments,
                            permissions,
                            approval,
                            timeout_ms,
                            outbox_topic,
                        } => {
                            assert_eq!(tool_name, "charge_customer");
                            assert_eq!(arguments, &serde_json::json!({}));
                            assert!(permissions.is_empty());
                            assert_eq!(*approval, None);
                            assert_eq!(*timeout_ms, None);
                            assert_eq!(*outbox_topic, None);
                        }
                        other => panic!("unexpected executor: {other:?}"),
                    }
                }
                NodeDefinition::Loop {
                    id,
                    body,
                    condition,
                    ..
                } if id == "poll" => {
                    loop_count += 1;
                    match body {
                        TaskExecutorDef::Tool {
                            tool_name,
                            arguments,
                            ..
                        } => {
                            assert_eq!(tool_name, "poll_status");
                            assert_eq!(arguments["job"], "{{ input.job }}");
                        }
                        other => panic!("unexpected loop executor: {other:?}"),
                    }
                    match condition {
                        LoopConditionDef::Count { max } => assert_eq!(*max, 3),
                        other => panic!("unexpected loop condition: {other:?}"),
                    }
                }
                _ => {}
            }
        }
        assert_eq!(task_count, 2);
        assert_eq!(loop_count, 1);

        let toml = r#"
[metadata]
id = "tool_toml"
name = "Tool TOML"

[[nodes]]
type = "start"
id = "start"

[[nodes]]
type = "task"
id = "lookup"
name = "Lookup"
executor_type = "tool"
tool_name = "query_orders"
arguments = { limit = 1 }
permissions = ["orders:read"]
approval = "pending"
timeout_ms = 1000
outbox_topic = "orders.outbox"

[[nodes]]
type = "task"
id = "alias"
name = "Alias"
executor_type = "tool"
tool = "charge_customer"

[[nodes]]
type = "end"
id = "end"

[[edges]]
from = "start"
to = "lookup"

[[edges]]
from = "lookup"
to = "alias"

[[edges]]
from = "alias"
to = "end"
"#;
        let def = WorkflowDslParser::from_toml(toml).unwrap();
        let tool = def
            .nodes
            .iter()
            .find_map(|node| match node {
                NodeDefinition::Task { id, executor, .. } if id == "lookup" => Some(executor),
                _ => None,
            })
            .expect("lookup node");
        match tool {
            TaskExecutorDef::Tool {
                tool_name,
                permissions,
                approval,
                timeout_ms,
                outbox_topic,
                ..
            } => {
                assert_eq!(tool_name, "query_orders");
                assert_eq!(permissions, &vec!["orders:read".to_string()]);
                assert_eq!(*approval, Some(ToolApprovalStatus::Pending));
                assert_eq!(*timeout_ms, Some(1000));
                assert_eq!(outbox_topic.as_deref(), Some("orders.outbox"));
            }
            other => panic!("unexpected executor: {other:?}"),
        }
    }

    #[test]
    fn rejects_invalid_tool_executor_definitions() {
        let empty_name = minimal_yaml(
            r#"
  - type: task
    id: tool
    name: Tool
    executor_type: tool
    tool_name: " "
"#,
            "  - from: tool\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&empty_name).is_err());

        let secrets_permission = minimal_yaml(
            r#"
  - type: task
    id: tool
    name: Tool
    executor_type: tool
    tool_name: query
    permissions: ["secrets.read"]
"#,
            "  - from: tool\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&secrets_permission).is_err());

        let zero_timeout = minimal_yaml(
            r#"
  - type: task
    id: tool
    name: Tool
    executor_type: tool
    tool_name: query
    timeout_ms: 0
"#,
            "  - from: tool\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&zero_timeout).is_err());

        let bad_outbox = minimal_yaml(
            r#"
  - type: task
    id: tool
    name: Tool
    executor_type: tool
    tool_name: query
    outbox_topic: "{{ input.topic "
"#,
            "  - from: tool\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&bad_outbox).is_err());

        let secrets_arg = minimal_yaml(
            r#"
  - type: task
    id: tool
    name: Tool
    executor_type: tool
    tool_name: query
    arguments:
      token: "{{ secrets.api_key }}"
"#,
            "  - from: tool\n    to: end\n",
        );
        assert!(WorkflowDslParser::from_yaml(&secrets_arg).is_err());
    }

    #[test]
    fn parses_toml_and_json() {
        let toml = r#"
[metadata]
id = "toml_flow"
name = "TOML Flow"
version = "1.0.0"

[[nodes]]
type = "start"
id = "start"

[[nodes]]
type = "task"
id = "noop"
name = "Noop"
executor_type = "none"

[[nodes]]
type = "end"
id = "end"

[[edges]]
from = "start"
to = "noop"

[[edges]]
from = "noop"
to = "end"
"#;
        let def = WorkflowDslParser::from_toml(toml).unwrap();
        assert_eq!(def.metadata.id, "toml_flow");
        let json = serde_json::to_string(&def).unwrap();
        let from_json = WorkflowDslParser::from_json(&json).unwrap();
        assert_eq!(from_json.metadata.id, "toml_flow");
    }
}
