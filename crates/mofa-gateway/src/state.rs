//! Shared application state for the control-plane server

use crate::inference_bridge::InferenceBridge;
use crate::middleware::RateLimiter;
#[cfg(feature = "enterprise")]
use mofa_foundation::data::PostgresDataSourceService;
#[cfg(feature = "enterprise")]
use mofa_foundation::enterprise::EnterpriseServices;
use mofa_foundation::inference::OrchestratorConfig;
#[cfg(feature = "enterprise")]
use mofa_foundation::workflow::WorkflowRuntime;
use mofa_kernel::ObjectStore;
use mofa_runtime::agent::registry::AgentRegistry;
use std::sync::Arc;

/// State shared across all request handlers
#[derive(Clone)]
pub struct AppState {
    /// Agent registry - source of truth for all running agents
    pub registry: Arc<AgentRegistry>,
    /// Per-client rate limiter
    pub rate_limiter: Arc<RateLimiter>,
    /// Inference bridge - connects to InferenceOrchestrator (optional)
    pub inference_bridge: Option<Arc<InferenceBridge>>,
    /// Optional object store for file upload/download endpoints.
    ///
    /// Held as `Arc<dyn ObjectStore>` (the kernel trait) so that `AppState`
    /// remains decoupled from any concrete storage implementation.
    /// `None` when the `s3` feature is disabled or no store was configured.
    pub s3: Option<Arc<dyn ObjectStore>>,
    /// Maximum allowed upload size in bytes.
    ///
    /// Uploads that exceed this limit are rejected with `413 Payload Too Large`.
    /// `None` means no limit is enforced.
    pub max_upload_bytes: Option<u64>,
    /// Socket.IO handle + namespace used to emit real-time upload events.
    ///
    /// Only present when the `socketio` feature is enabled and a Socket.IO
    /// bridge was configured via `GatewayServer::with_socket_io`.
    #[cfg(feature = "socketio")]
    pub socketio: Option<(socketioxide::SocketIo, String)>,
    /// Optional enterprise billing services. `None` disables the enterprise
    /// API routes (they return `501 Not Implemented`).
    #[cfg(feature = "enterprise")]
    pub enterprise: Option<Arc<EnterpriseServices>>,
    /// Optional durable workflow runtime. `None` disables workflow API routes
    /// (they return `501 Not Implemented`).
    #[cfg(feature = "enterprise")]
    pub workflow: Option<Arc<WorkflowRuntime>>,
    /// Optional tenant-scoped data source service for the data source API and
    /// `sql` workflow nodes.
    #[cfg(feature = "enterprise")]
    pub data_sources: Option<Arc<PostgresDataSourceService>>,
}

impl AppState {
    /// Create a new `AppState` wrapping the given `AgentRegistry`.
    pub fn new(registry: Arc<AgentRegistry>, rate_limiter: Arc<RateLimiter>) -> Self {
        Self {
            registry,
            rate_limiter,
            inference_bridge: None,
            s3: None,
            max_upload_bytes: None,
            #[cfg(feature = "socketio")]
            socketio: None,
            #[cfg(feature = "enterprise")]
            enterprise: None,
            #[cfg(feature = "enterprise")]
            workflow: None,
            #[cfg(feature = "enterprise")]
            data_sources: None,
        }
    }

    /// Create a new `AppState` with an inference bridge.
    pub fn with_inference_bridge(
        registry: Arc<AgentRegistry>,
        rate_limiter: Arc<RateLimiter>,
        orchestrator_config: OrchestratorConfig,
    ) -> Self {
        let bridge = InferenceBridge::new(orchestrator_config);
        Self {
            registry,
            rate_limiter,
            inference_bridge: Some(Arc::new(bridge)),
            s3: None,
            max_upload_bytes: None,
            #[cfg(feature = "socketio")]
            socketio: None,
            #[cfg(feature = "enterprise")]
            enterprise: None,
            #[cfg(feature = "enterprise")]
            workflow: None,
            #[cfg(feature = "enterprise")]
            data_sources: None,
        }
    }

    /// Set the maximum allowed upload size in bytes.
    pub fn with_max_upload_bytes(mut self, max_bytes: u64) -> Self {
        self.max_upload_bytes = Some(max_bytes);
        self
    }

    /// Attach enterprise billing services to this state.
    #[cfg(feature = "enterprise")]
    pub fn with_enterprise(mut self, services: Arc<EnterpriseServices>) -> Self {
        self.enterprise = Some(services);
        self
    }

    /// Attach a durable workflow runtime to this state.
    #[cfg(feature = "enterprise")]
    pub fn with_workflow(mut self, runtime: Arc<WorkflowRuntime>) -> Self {
        self.workflow = Some(runtime);
        self
    }

    /// Attach a data source service to this state.
    #[cfg(feature = "enterprise")]
    pub fn with_data_sources(mut self, data_sources: Arc<PostgresDataSourceService>) -> Self {
        self.data_sources = Some(data_sources);
        self
    }

    /// Attach a Socket.IO handle for server-side event emission.
    #[cfg(feature = "socketio")]
    pub fn with_socketio(
        mut self,
        io: socketioxide::SocketIo,
        namespace: impl Into<String>,
    ) -> Self {
        self.socketio = Some((io, namespace.into()));
        self
    }
}
