//! Request handlers for the control-plane API

pub mod agents;
pub mod chat;
#[cfg(feature = "enterprise")]
pub mod enterprise;
pub mod files;
pub mod health;
pub mod local_llm;
pub mod openai;
#[cfg(feature = "enterprise")]
pub mod workflow;

pub use agents::agents_router;
pub use chat::chat_router;
#[cfg(feature = "enterprise")]
pub use enterprise::enterprise_router;
pub use files::files_router;
pub use health::health_router;
pub use local_llm::*;
pub use openai::openai_router;
#[cfg(feature = "enterprise")]
pub use workflow::workflow_router;
