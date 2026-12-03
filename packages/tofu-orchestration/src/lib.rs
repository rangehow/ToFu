//! Pure-Rust orchestration domain engine for ToFu.

pub mod adoption;
pub mod chat_projection;
pub mod contracts;
pub mod engine_runtime;
pub mod events;
pub mod graph;
pub mod io_plane;
pub mod journal;
pub mod lifecycle;
pub mod loop_engine;
pub mod recovery_runtime;
pub mod rpc;
pub mod runner_policy;
pub mod runtime_state;
pub mod service_plane;
pub mod specs;
pub mod usage_accounting;
pub mod validation;
