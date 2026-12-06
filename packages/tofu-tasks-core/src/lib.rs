//! First-party core task domains: system prompt, Turn trace, request
//! inspector, snapshot delta, wire fingerprint, model config/replay,
//! policies/modes, delivery/events, execution/rounds, runtime/workspace and
//! lifecycle.

pub mod deep_costs_lifecycle;
pub mod deep_delivery_events;
pub mod deep_execution_rounds;
pub mod deep_policy_modes;
pub mod deep_runtime_workspace;
pub mod deep_trace_replay_inspector;
pub mod delivery_and_events;
pub mod error;
pub mod execution_and_rounds;
pub mod lifecycle_and_delivery;
pub mod model_and_replay;
pub mod native_runtime;
pub mod policy_and_modes;
pub mod request_inspector;
pub mod rpc;
pub mod runtime_and_workspace;
pub mod system_prompt;
pub mod turn_trace;
pub mod wire_fingerprint;
