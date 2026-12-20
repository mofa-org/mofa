//! ReAct Actor 实现
//! ReAct Actor implementation
//!
//! 基于 ractor 的 ReAct Agent Actor 实现
//! ReAct Agent Actor implementation based on ractor

use super::core::{CancelSignal, ReActAgent, ReActConfig, ReActResult, ReActStep, ReActTool};
use crate::llm::{LLMAgent, LLMError, LLMResult};
use ractor::{Actor, ActorProcessingErr, ActorRef};
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

/// ReAct Actor 消息类型
/// ReAct Actor message types
pub enum ReActMessage {
    /// 执行任务
    /// Execute task
    RunTask {
        task: String,
        reply: oneshot::Sender<LLMResult<ReActResult>>,
    },
    /// 执行任务并流式返回步骤
    /// Execute task with streaming steps
    RunTaskStreaming {
        task: String,
        step_tx: mpsc::Sender<ReActStep>,
        reply: oneshot::Sender<LLMResult<ReActResult>>,
    },
    /// 注册工具
    /// Register tool
    RegisterTool { tool: Arc<dyn ReActTool> },
    /// 获取状态
    /// Get status
    GetStatus {
        reply: oneshot::Sender<ReActActorStatus>,
    },
    /// 取消当前任务
    /// Cancel current task
    CancelTask,
    /// 停止 Actor
    /// Stop the Actor
    Stop,
    /// Internal completion notification from spawned task execution
    #[doc(hidden)]
    TaskFinished { task_id: String, success: bool },
}

impl fmt::Debug for ReActMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RunTask { task, .. } => f.debug_struct("RunTask").field("task", task).finish(),
            Self::RunTaskStreaming { task, .. } => f
                .debug_struct("RunTaskStreaming")
                .field("task", task)
                .finish(),
            Self::RegisterTool { tool } => f
                .debug_struct("RegisterTool")
                .field("tool_name", &tool.name())
                .finish(),
            Self::GetStatus { .. } => f.debug_struct("GetStatus").finish(),
            Self::CancelTask => f.debug_struct("CancelTask").finish(),
            Self::Stop => f.debug_struct("Stop").finish(),
            Self::TaskFinished { task_id, success } => f
                .debug_struct("TaskFinished")
                .field("task_id", task_id)
                .field("success", success)
                .finish(),
        }
    }
}

/// ReAct Actor 状态
/// ReAct Actor status
#[derive(Debug, Clone)]
pub struct ReActActorStatus {
    /// Actor ID
    /// Actor ID
    pub id: String,
    /// 是否正在执行任务
    /// Whether a task is running
    pub is_running: bool,
    /// 已完成的任务数
    /// Number of completed tasks
    pub completed_tasks: usize,
    /// 注册的工具数
    /// Number of registered tools
    pub tool_count: usize,
    /// 当前任务 ID
    /// Current task ID
    pub current_task_id: Option<String>,
}

/// ReAct Actor 内部状态
/// ReAct Actor internal state
pub struct ReActActorState {
    /// ReAct Agent 实例
    /// ReAct Agent instance
    agent: Option<Arc<ReActAgent>>,
    /// LLM Agent (用于延迟初始化)
    /// LLM Agent (for lazy initialization)
    llm: Option<Arc<LLMAgent>>,
    /// 配置
    /// Configuration
    config: ReActConfig,
    /// 待注册的工具
    /// Tools pending registration
    pending_tools: Vec<Arc<dyn ReActTool>>,
    /// 是否正在运行任务
    /// Whether a task is currently running
    is_running: bool,
    /// 已完成任务数
    /// Number of tasks completed
    completed_tasks: usize,
    /// 当前任务 ID
    /// ID of the current task
    current_task_id: Option<String>,
    /// 协作式取消信号
    /// Cooperative cancellation signal
    cancel_signal: CancelSignal,
}

impl ReActActorState {
    pub fn new(llm: Arc<LLMAgent>, config: ReActConfig) -> Self {
        Self {
            agent: None,
            llm: Some(llm),
            config,
            pending_tools: Vec::new(),
            is_running: false,
            completed_tasks: 0,
            current_task_id: None,
            cancel_signal: CancelSignal::new(),
        }
    }

    /// 确保 Agent 已初始化
    /// Ensure the Agent is initialized
    async fn ensure_agent(&mut self) -> LLMResult<Arc<ReActAgent>> {
        if self.agent.is_none() {
            let llm = self
                .llm
                .take()
                .ok_or_else(|| LLMError::ConfigError("LLM already consumed".to_string()))?;

            let agent = Arc::new(ReActAgent::new(llm, self.config.clone()));

            // 注册待注册的工具
            // Register tools pending registration
            for tool in self.pending_tools.drain(..) {
                agent.register_tool(tool).await;
            }

            self.agent = Some(agent);
        }

        self.agent
            .as_ref()
            .map(Arc::clone)
            .ok_or_else(|| LLMError::Other("Agent not initialized".to_string()))
    }
}

/// ReAct Actor
/// ReAct Actor
pub struct ReActActor;

impl ReActActor {
    /// 创建新的 ReAct Actor
    /// Create a new ReAct Actor
    pub fn new() -> Self {
        Self
    }
}

impl Default for ReActActor {
    fn default() -> Self {
        Self::new()
    }
}

impl Actor for ReActActor {
    type Msg = ReActMessage;
    type State = ReActActorState;
    type Arguments = (Arc<LLMAgent>, ReActConfig, Vec<Arc<dyn ReActTool>>);

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let (llm, config, tools) = args;
        let mut state = ReActActorState::new(llm, config);
        state.pending_tools = tools;
        Ok(state)
    }

    fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> impl Future<Output = Result<(), ActorProcessingErr>> + Send {
        // 我们需要在 future 之前处理 state 的可变借用
        // We need to handle mutable borrowing of state before the future
        // 为了避免生命周期问题，我们需要将处理逻辑分离出来
        // To avoid lifetime issues, we separate the processing logic
        handle_message(myself, message, state)
    }
}

async fn spawn_execution(
    myself: ActorRef<ReActMessage>,
    state: &mut ReActActorState,
    task: String,
    step_tx: Option<mpsc::Sender<ReActStep>>,
    reply: oneshot::Sender<LLMResult<ReActResult>>,
) {
    if state.is_running {
        let _ = reply.send(Err(LLMError::Other(
            "Agent is already running a task".to_string(),
        )));
        return;
    }

    let agent = match state.ensure_agent().await {
        Ok(agent) => agent,
        Err(e) => {
            let _ = reply.send(Err(e));
            return;
        }
    };

    state.is_running = true;
    state.cancel_signal.reset();
    let task_id = uuid::Uuid::now_v7().to_string();
    state.current_task_id = Some(task_id.clone());
    let cancel = state.cancel_signal.clone();

    tokio::spawn(async move {
        let result = match step_tx {
            Some(tx) => agent.run_streaming_cancellable(&task, tx, &cancel).await,
            None => agent.run_cancellable(&task, &cancel).await,
        };
        let success = result.as_ref().is_ok_and(|r| r.success);
        let _ = reply.send(result);
        let _ = myself.send_message(ReActMessage::TaskFinished { task_id, success });
    });
}

/// 处理消息的异步函数
/// Async function to handle messages
async fn handle_message(
    myself: ActorRef<ReActMessage>,
    message: ReActMessage,
    state: &mut ReActActorState,
) -> Result<(), ActorProcessingErr> {
    match message {
        ReActMessage::RunTask { task, reply } => {
            spawn_execution(myself, state, task, None, reply).await;
        }

        ReActMessage::RunTaskStreaming {
            task,
            step_tx,
            reply,
        } => {
            spawn_execution(myself, state, task, Some(step_tx), reply).await;
        }

        ReActMessage::RegisterTool { tool } => {
            if let Some(ref agent) = state.agent {
                agent.register_tool(tool).await;
            } else {
                state.pending_tools.push(tool);
            }
        }

        ReActMessage::GetStatus { reply } => {
            let tool_count = if let Some(ref agent) = state.agent {
                agent.get_tools().await.len()
            } else {
                state.pending_tools.len()
            };

            let status = ReActActorStatus {
                id: state.current_task_id.clone().unwrap_or_default(),
                is_running: state.is_running,
                completed_tasks: state.completed_tasks,
                tool_count,
                current_task_id: state.current_task_id.clone(),
            };

            let _ = reply.send(status);
        }

        ReActMessage::CancelTask => {
            state.cancel_signal.cancel();
        }

        ReActMessage::Stop => {
            state.cancel_signal.cancel();
            myself.stop(Some("Stop requested".to_string()));
        }

        ReActMessage::TaskFinished { task_id, success } => {
            if state.current_task_id.as_deref() == Some(task_id.as_str()) {
                state.is_running = false;
                state.current_task_id = None;
                if success {
                    state.completed_tasks += 1;
                }
            }
        }
    }

    Ok(())
}

/// ReAct Actor 引用包装
/// ReAct Actor reference wrapper
///
/// 提供便捷的方法与 ReAct Actor 交互
/// Provides convenient methods to interact with ReAct Actor
pub struct ReActActorRef {
    actor: ActorRef<ReActMessage>,
}

impl ReActActorRef {
    /// 从 ActorRef 创建
    /// Create from ActorRef
    pub fn new(actor: ActorRef<ReActMessage>) -> Self {
        Self { actor }
    }

    /// 执行任务
    /// Execute task
    pub async fn run_task(&self, task: impl Into<String>) -> LLMResult<ReActResult> {
        let (tx, rx) = oneshot::channel();
        self.actor
            .send_message(ReActMessage::RunTask {
                task: task.into(),
                reply: tx,
            })
            .map_err(|e| LLMError::Other(format!("Failed to send message: {}", e)))?;

        rx.await
            .map_err(|e| LLMError::Other(format!("Failed to receive response: {}", e)))?
    }

    /// 执行任务并流式返回步骤
    /// Execute task with streaming steps
    pub async fn run_task_streaming(
        &self,
        task: impl Into<String>,
    ) -> LLMResult<(
        mpsc::Receiver<ReActStep>,
        oneshot::Receiver<LLMResult<ReActResult>>,
    )> {
        let (step_tx, step_rx) = mpsc::channel(100);
        let (result_tx, result_rx) = oneshot::channel();

        self.actor
            .send_message(ReActMessage::RunTaskStreaming {
                task: task.into(),
                step_tx,
                reply: result_tx,
            })
            .map_err(|e| LLMError::Other(format!("Failed to send message: {}", e)))?;

        Ok((step_rx, result_rx))
    }

    /// 注册工具
    /// Register tool
    pub fn register_tool(&self, tool: Arc<dyn ReActTool>) -> LLMResult<()> {
        self.actor
            .send_message(ReActMessage::RegisterTool { tool })
            .map_err(|e| LLMError::Other(format!("Failed to register tool: {}", e)))
    }

    /// 获取状态
    /// Get status
    pub async fn get_status(&self) -> LLMResult<ReActActorStatus> {
        let (tx, rx) = oneshot::channel();
        self.actor
            .send_message(ReActMessage::GetStatus { reply: tx })
            .map_err(|e| LLMError::Other(format!("Failed to send message: {}", e)))?;

        rx.await
            .map_err(|e| LLMError::Other(format!("Failed to receive status: {}", e)))
    }

    /// 取消当前任务
    /// Cancel current task
    pub fn cancel_task(&self) -> LLMResult<()> {
        self.actor
            .send_message(ReActMessage::CancelTask)
            .map_err(|e| LLMError::Other(format!("Failed to cancel task: {}", e)))
    }

    /// 停止 Actor
    /// Stop the Actor
    pub fn stop(&self) -> LLMResult<()> {
        self.actor
            .send_message(ReActMessage::Stop)
            .map_err(|e| LLMError::Other(format!("Failed to stop actor: {}", e)))
    }

    /// 获取内部 ActorRef
    /// Get internal ActorRef
    pub fn inner(&self) -> &ActorRef<ReActMessage> {
        &self.actor
    }
}

/// 启动 ReAct Actor
/// Spawn ReAct Actor
///
/// # 示例
/// # Example
///
/// ```rust,ignore
/// let (actor_ref, handle) = spawn_react_actor(
///     "my-react-agent",
///     llm_agent,
///     ReActConfig::default(),
///     vec![Arc::new(SearchTool)],
/// ).await?;
///
/// let result = actor_ref.run_task("What is Rust?").await?;
/// ```
pub async fn spawn_react_actor(
    name: impl Into<String>,
    llm: Arc<LLMAgent>,
    config: ReActConfig,
    tools: Vec<Arc<dyn ReActTool>>,
) -> LLMResult<(ReActActorRef, tokio::task::JoinHandle<()>)> {
    let (actor_ref, handle) =
        Actor::spawn(Some(name.into()), ReActActor::new(), (llm, config, tools))
            .await
            .map_err(|e| LLMError::Other(format!("Failed to spawn actor: {}", e)))?;

    Ok((ReActActorRef::new(actor_ref), handle))
}

/// AutoAgent - 自动选择最佳策略的智能 Agent
/// AutoAgent - Smart Agent that selects optimal strategy
///
/// 根据任务类型自动选择：
/// Automatically selects based on task type:
/// - 简单问答：直接 LLM 回答
/// - Simple Q&A: Direct LLM response
/// - 需要搜索：使用搜索工具
/// - Needs search: Use search tools
/// - 需要计算：使用计算工具
/// - Needs calculation: Use calculation tools
/// - 复杂任务：使用完整 ReAct 循环
/// - Complex tasks: Use full ReAct loop
pub struct AutoAgent {
    /// ReAct Agent
    /// ReAct Agent
    react_agent: Arc<ReActAgent>,
    /// 直接 LLM Agent (用于简单问答)
    /// Direct LLM Agent (for simple Q&A)
    llm: Arc<LLMAgent>,
    /// 是否启用自动模式选择
    /// Whether auto-mode selection is enabled
    auto_mode: bool,
}

impl AutoAgent {
    /// 创建 AutoAgent
    /// Create AutoAgent
    pub fn new(llm: Arc<LLMAgent>, react_agent: Arc<ReActAgent>) -> Self {
        Self {
            react_agent,
            llm,
            auto_mode: true,
        }
    }

    /// 设置是否自动选择模式
    /// Set whether to auto-select mode
    pub fn with_auto_mode(mut self, enabled: bool) -> Self {
        self.auto_mode = enabled;
        self
    }

    /// 执行任务
    /// Execute task
    pub async fn run(&self, task: impl Into<String>) -> LLMResult<AutoAgentResult> {
        let task = task.into();
        let start = std::time::Instant::now();

        if !self.auto_mode {
            // 强制使用 ReAct
            // Force use ReAct
            let result = self.react_agent.run(&task).await?;
            let answer = result.answer.clone();
            return Ok(AutoAgentResult {
                mode: ExecutionMode::ReAct,
                answer,
                react_result: Some(result),
                duration_ms: start.elapsed().as_millis() as u64,
            });
        }

        // 分析任务复杂度
        // Analyze task complexity
        let complexity = self.analyze_complexity(&task).await;

        match complexity {
            TaskComplexity::Simple => {
                // 直接 LLM 回答
                // Direct LLM response
                let answer = self.llm.ask(&task).await?;
                Ok(AutoAgentResult {
                    mode: ExecutionMode::Direct,
                    answer,
                    react_result: None,
                    duration_ms: start.elapsed().as_millis() as u64,
                })
            }
            TaskComplexity::RequiresTool | TaskComplexity::Complex => {
                // 使用 ReAct
                // Use ReAct
                let result = self.react_agent.run(&task).await?;
                let answer = result.answer.clone();
                Ok(AutoAgentResult {
                    mode: ExecutionMode::ReAct,
                    answer,
                    react_result: Some(result),
                    duration_ms: start.elapsed().as_millis() as u64,
                })
            }
        }
    }

    /// 分析任务复杂度
    /// Analyze task complexity
    async fn analyze_complexity(&self, task: &str) -> TaskComplexity {
        // 简单的关键词分析
        // Simple keyword analysis
        let task_lower = task.to_lowercase();

        // 需要工具的关键词
        // Keywords requiring tools
        let tool_keywords = [
            "search",
            "find",
            "lookup",
            "calculate",
            "compute",
            "weather",
            "current",
            "latest",
            "today",
            "now",
        ];

        // 复杂任务关键词
        // Keywords for complex tasks
        let complex_keywords = [
            "analyze",
            "compare",
            "research",
            "investigate",
            "step by step",
            "explain in detail",
        ];

        for keyword in complex_keywords {
            if task_lower.contains(keyword) {
                return TaskComplexity::Complex;
            }
        }

        for keyword in tool_keywords {
            if task_lower.contains(keyword) {
                return TaskComplexity::RequiresTool;
            }
        }

        // 问号数量
        // Count of question marks
        let question_marks = task.matches('?').count();
        if question_marks > 1 {
            return TaskComplexity::Complex;
        }

        TaskComplexity::Simple
    }
}

/// 任务复杂度
/// Task complexity
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskComplexity {
    /// 简单任务 - 直接 LLM 回答
    /// Simple task - Direct LLM answer
    Simple,
    /// 需要工具 - 使用单个工具
    /// Needs tool - Use single tool
    RequiresTool,
    /// 复杂任务 - 使用完整 ReAct 循环
    /// Complex task - Use full ReAct loop
    Complex,
}

/// 执行模式
/// Execution mode
#[derive(Debug, Clone)]
pub enum ExecutionMode {
    /// 直接 LLM 回答
    /// Direct LLM answer
    Direct,
    /// ReAct 模式
    /// ReAct mode
    ReAct,
}

/// AutoAgent 执行结果
/// AutoAgent execution result
#[derive(Debug, Clone)]
pub struct AutoAgentResult {
    /// 执行模式
    /// Execution mode
    pub mode: ExecutionMode,
    /// 答案
    /// The answer
    pub answer: String,
    /// ReAct 结果 (如果使用 ReAct 模式)
    /// ReAct result (if ReAct mode used)
    pub react_result: Option<ReActResult>,
    /// 耗时 (毫秒)
    /// Duration (milliseconds)
    pub duration_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::agent::LLMAgentConfig;
    use crate::llm::provider::LLMProvider;
    use crate::llm::types::{ChatCompletionRequest, ChatCompletionResponse, ChatMessage, Choice};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    use tokio::sync::Notify;

    struct ControllableMockProvider {
        slow_mode: Arc<AtomicBool>,
        started: Arc<Notify>,
    }

    #[async_trait]
    impl LLMProvider for ControllableMockProvider {
        fn name(&self) -> &str {
            "mock-react"
        }

        fn default_model(&self) -> &str {
            "mock-model"
        }

        fn supported_models(&self) -> Vec<&str> {
            vec!["mock-model"]
        }

        async fn chat(&self, _request: ChatCompletionRequest) -> LLMResult<ChatCompletionResponse> {
            self.started.notify_one();
            if self.slow_mode.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
            Ok(ChatCompletionResponse {
                id: "resp-1".to_string(),
                object: "chat.completion".to_string(),
                created: 1,
                model: "mock-model".to_string(),
                choices: vec![Choice {
                    index: 0,
                    message: ChatMessage::assistant("Final Answer: done"),
                    finish_reason: None,
                    logprobs: None,
                }],
                usage: None,
                system_fingerprint: None,
            })
        }
    }

    fn make_test_llm(slow_mode: Arc<AtomicBool>, started: Arc<Notify>) -> Arc<LLMAgent> {
        let provider = Arc::new(ControllableMockProvider { slow_mode, started });
        Arc::new(LLMAgent::new(LLMAgentConfig::default(), provider))
    }

    #[tokio::test]
    async fn cancel_task_interrupts_in_flight_run_task_and_resets_for_next() {
        let slow_mode = Arc::new(AtomicBool::new(true));
        let started = Arc::new(Notify::new());
        let llm = make_test_llm(Arc::clone(&slow_mode), Arc::clone(&started));

        let (actor_ref, handle) =
            spawn_react_actor("test-cancel-run", llm, ReActConfig::default(), vec![])
                .await
                .unwrap();
        let actor_ref = Arc::new(actor_ref);

        let runner_ref = Arc::clone(&actor_ref);
        let task_handle = tokio::spawn(async move { runner_ref.run_task("slow task").await });

        started.notified().await;
        let status_during = actor_ref.get_status().await.unwrap();
        assert!(status_during.is_running);

        actor_ref.cancel_task().unwrap();

        let res = tokio::time::timeout(Duration::from_secs(1), task_handle)
            .await
            .expect("cancelled task should finish promptly")
            .unwrap()
            .unwrap();
        assert!(!res.success);
        assert_eq!(res.error.as_deref(), Some("Task cancelled"));

        // Allow TaskFinished to settle, then verify a subsequent task runs cleanly.
        tokio::task::yield_now().await;
        slow_mode.store(false, Ordering::Release);
        let next_res = actor_ref.run_task("fast task").await.unwrap();
        assert!(next_res.success);
        assert_eq!(next_res.answer, "done");

        let status_after = actor_ref.get_status().await.unwrap();
        assert!(!status_after.is_running);
        assert_eq!(status_after.completed_tasks, 1);

        actor_ref.stop().unwrap();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn cancel_task_interrupts_in_flight_run_task_streaming() {
        let slow_mode = Arc::new(AtomicBool::new(true));
        let started = Arc::new(Notify::new());
        let llm = make_test_llm(Arc::clone(&slow_mode), Arc::clone(&started));

        let (actor_ref, handle) =
            spawn_react_actor("test-cancel-stream", llm, ReActConfig::default(), vec![])
                .await
                .unwrap();

        let (_step_rx, result_rx) = actor_ref.run_task_streaming("slow stream").await.unwrap();

        started.notified().await;
        actor_ref.cancel_task().unwrap();

        let res = tokio::time::timeout(Duration::from_secs(1), result_rx)
            .await
            .expect("cancelled streaming task should finish promptly")
            .unwrap()
            .unwrap();
        assert!(!res.success);
        assert_eq!(res.error.as_deref(), Some("Task cancelled"));

        actor_ref.stop().unwrap();
        let _ = handle.await;
    }
}
