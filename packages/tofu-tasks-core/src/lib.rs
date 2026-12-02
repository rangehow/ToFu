//! Pure-Rust core task domain engine for Tofu (Phase 5 Wave 11D).
//!
//! Standalone crate (`rlib` + `tofu-tasks-core-cli`) with zero `libpython`
//! linkage, `#![forbid(unsafe_code)]`, and zero CPU/RAM-sized execution caps.

pub mod delivery_and_events;
pub mod error;
pub mod execution_and_rounds;
pub mod lifecycle_and_delivery;
pub mod model_and_replay;
pub mod policy_and_modes;
pub mod request_inspector;
pub mod rpc;
pub mod runtime_and_workspace;
pub mod system_prompt;
pub mod turn_trace;
pub mod wire_fingerprint;
