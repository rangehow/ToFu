//! Pure-Rust tasks runtime domain engine (`tofu-tasks-runtime`).
//!
//! Covers pure-domain logic retired from:
//! - `lib/tasks_pkg/cache_tracking/`
//! - `lib/tasks_pkg/context_composer/`
//! - `lib/tasks_pkg/tool_dispatch/`
//! - `lib/tasks_pkg/orchestrator/`

pub mod cache_tracking;
pub mod context_composer;
pub mod crypto;
pub mod orchestrator;
pub mod rpc;
pub mod tool_dispatch;

pub use rpc::{RpcEngine, RpcError};
