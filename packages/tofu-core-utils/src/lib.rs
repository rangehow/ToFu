//! First-party shared utilities and domain modules: artifacts, design-system
//! data, cost engine/experiments, durable workers, error envelopes, file
//! history, Git integration, key stats, model catalog, network/proxy/auth,
//! ops state, pricing, telemetry/trajectory, turn contracts/projection/timeline,
//! vault/API utilities and compatibility helpers.

#![forbid(unsafe_code)]

pub mod artifacts;
pub mod cost_engine;
pub mod cost_experiments;
pub mod design_sys;
pub mod error;
pub mod experiments;
pub mod git_benchmark;
pub mod json_store;
pub mod key_stats;
pub mod llm_sanitize;
#[cfg(unix)]
pub mod mcp_settings;
pub mod network_auth;
pub mod ops_state;
pub mod pricing;
pub mod provider_endpoint;
pub mod pycompat;
pub mod runtime_layout;
pub mod self_update;
pub mod server_config;
pub mod telemetry_traj;
pub mod turn_contracts;
pub mod turn_projection;
pub mod turn_timeline;
pub mod untrusted_fence;
pub mod vault_api_utils;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
