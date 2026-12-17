//! Resident agent execution core.
//!
//! `src/engine/` owns model rounds, tool effects, settlement, fallback,
//! checkpoints and compaction admission.
//! `packages/tofu-server/src/execution_host/` owns the production
//! start/steer/abort boundary; the resident `tofu-engine` runs this loop.
//!
//! The standalone binary and the wire/replay modules (`canonical`, `reasoning`,
//! `route`, `schema`, `tool_wire`, `call_ids`, `wire`) retain provider and
//! tool-call replay evidence. `docs/RUST_REWRITE_EVIDENCE.md` records what that
//! evidence covers and what it does not.

pub mod call_ids;
pub mod canonical;
pub mod engine;
pub mod engine_cli;
pub mod family;
pub use tofu_core_utils::pyjson;
pub mod reasoning;
pub mod round;
pub mod route;
pub mod schema;
pub mod stream;
pub mod tool_wire;
pub mod tools_catalog;
pub mod wire;
