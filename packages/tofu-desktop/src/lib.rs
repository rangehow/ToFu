//! Pure-Rust desktop bridge state authority for ToFu.
//!
//! Owns agent liveness, the command queue and claims, output streams and
//! device routing state. Pure ordering and admission plans come from
//! `tofu-runtime-ops`; this crate applies them to owned state in-process.
#![forbid(unsafe_code)]

pub mod config;
pub mod error;
pub mod state;

pub use error::{DesktopError, DesktopResult};
pub use state::DesktopEngine;
pub use tofu_runtime_ops::desktop::adapter::dispatch as adapter_operation;
pub use tofu_runtime_ops::desktop::node_registry::pending_poll_fingerprint;
pub use tofu_runtime_ops::desktop::pairing::dispatch as pairing_operation;

#[cfg(test)]
mod tests;
