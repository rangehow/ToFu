//! Pure-Rust domain library for top-level `lib/*.py` modules (Phase 5 Wave 12F).

#![forbid(unsafe_code)]

pub mod cost_engine;
pub mod error;
pub mod git_benchmark;
pub mod network_auth;
pub mod ops_state;
pub mod pycompat;
pub mod rpc;
pub mod telemetry_traj;
pub mod turn_contracts;
pub mod turn_projection;
pub mod turn_timeline;
pub mod vault_api_utils;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: &str = "1";
