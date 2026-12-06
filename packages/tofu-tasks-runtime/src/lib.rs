//! First-party tasks runtime domains: context composer, cache tracking,
//! tool dispatch, orchestrator and JSON-lines RPC.

pub mod cache_tracking;
pub mod context_composer;
pub mod crypto;
pub mod orchestrator;
pub mod rpc;
pub mod tool_dispatch;

pub use rpc::{RpcEngine, RpcError};
