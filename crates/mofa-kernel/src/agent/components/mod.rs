//! Agent 组件模块
//! Agent component module
//!
//! 定义 Agent 的可插拔组件接口
//! Defines the pluggable component interfaces for the Agent

pub mod context_compressor;
pub mod coordination;
pub mod coordinator;
pub mod governance;
pub mod mcp;
pub mod memory;
pub mod planner;
pub mod reasoner;
pub mod tool;

pub use context_compressor::{
    CompressionMetrics, CompressionResult, CompressionStrategy, ContextCompressor,
};
pub use coordination::{
    ConflictInfo, CoordinationError, CoordinationResult, GovernanceConfig, HandoffPacket,
    MemoryObject, MemoryRef, MemoryScope, MemoryTier, ResolutionStrategy, RetryPolicy,
    TaskDescription, TraceContext,
};
pub use coordinator::{CoordinationPattern, Coordinator, DispatchResult, Task};
pub use governance::{
    CompensationHandler, IdempotencyAcquire, IdempotencyRecord, IdempotencyStatus, OutboxEntry,
    OutboxStatus, OutboxStore, ToolApprovalDecision, ToolApprovalProvider, ToolApprovalRequest,
    ToolApprovalStatus, ToolContext, ToolIdempotencyStore,
};
pub use mcp::{McpClient, McpServerConfig, McpServerInfo, McpToolInfo, McpTransportConfig};
pub use memory::{Embedder, Memory, MemoryItem, MemoryStats, MemoryValue, Message, MessageRole};
pub use planner::{
    CompletedStep, ExecutionPlan, MemoryItemSnapshot, PlannedStep, Planner, PlanningRequest,
};
pub use reasoner::{Decision, Reasoner, ReasoningResult, ThoughtStep};
pub use tool::{
    DynTool, DynToolWrapper, LLMTool, Tool, ToolDescriptor, ToolExt, ToolInput, ToolMetadata,
    ToolRegistry, ToolResult,
};
