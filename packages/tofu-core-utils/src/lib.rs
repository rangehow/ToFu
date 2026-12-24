//! First-party shared utilities and domain modules: artifacts, design-system
//! data, cost engine/experiments, durable workers, error envelopes, file
//! history, Git checkpoint parsing, key stats, model catalog, network/proxy/auth,
//! pricing, turn contracts/projection/timeline, and compatibility helpers.

#![forbid(unsafe_code)]

pub use tofu_bytes_util as bytes_util;

pub mod artifacts;
pub mod catalog_bundle;
pub mod cost_engine;
pub mod cost_experiments;
pub mod design_sys;
pub mod error;
pub mod experiments;
pub mod fernet;
pub mod git_checkpoint;
pub mod json_store;
pub mod key_stats;
pub mod llm_audit;
pub mod llm_sanitize;
pub mod mcp_settings;
pub mod network_auth;
pub mod pricing;
pub mod provider_endpoint;
pub mod pycompat;
pub mod pyjson;
pub mod resilient_http;
pub mod runtime_layout;
pub mod self_update;
pub mod server_config;
pub mod turn_contracts;
pub mod turn_intent;
pub mod turn_projection;
mod turn_timeline;
pub mod untrusted_fence;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
