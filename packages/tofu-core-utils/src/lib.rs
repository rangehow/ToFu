//! First-party shared utilities: artifacts, design-system data, cost
//! experiments, durable workers, error envelopes, file history, key stats,
//! model catalog, pricing and compatibility helpers.

#![forbid(unsafe_code)]

pub mod antigravity;
pub mod artifacts;
pub mod compat;
pub mod cost_experiments;
pub mod database_panel;
pub mod design_sys;
pub mod durable_worker;
pub mod error;
pub mod error_envelope;
pub mod experiments;
pub mod feishu;
pub mod file_history;
pub mod json_store;
pub mod key_stats;
pub mod llm_sanitize;
#[cfg(unix)]
pub mod mcp_settings;
pub mod model_catalog;
pub mod pricing;
pub mod provider_endpoint;
pub mod repo_map;
pub mod rpc;
pub mod self_update;
pub mod video_analysis;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
pub mod server_config;
