//! First-party shared utilities: artifacts, design-system data, cost
//! experiments, durable workers, error envelopes, file history, key stats,
//! model catalog, pricing and compatibility helpers.

#![forbid(unsafe_code)]

pub mod artifacts;
pub mod cost_experiments;
pub mod design_sys;
pub mod error;
pub mod experiments;
pub mod json_store;
pub mod key_stats;
pub mod llm_sanitize;
#[cfg(unix)]
pub mod mcp_settings;
pub mod pricing;
pub mod provider_endpoint;
pub mod self_update;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
pub mod server_config;
