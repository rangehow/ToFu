#![recursion_limit = "512"]
//! Rust lifecycle manager: Phase 2 of `docs/RUST_REWRITE_EVIDENCE.md`.
//!
//! Responsibility: own one project's desired/observed server state exactly
//! like `server_manager.LifecycleManager` behind the supervisor HTTP
//! protocol, so `serverctl.py`, the application's restart door and the
//! Android shell talk to it unchanged.
//!
//! Entry points: [`http::serve`] (the `tofu-manager manager` subcommand) and
//! [`manager::LifecycleManager`]. Dependencies: the standard library, libc,
//! serde_json, sha2 and rustls. All lifecycle policy, resource composition,
//! placement, bytecode cache, runtime replica selection, storage contract
//! binding, known-good retention/rollback, and background precertification
//! gating run natively in Rust; only the external preparation and resident
//! host children remain subprocess boundaries ([`preparation`], [`resident`]).
//!
//! Threads: one accept loop, one monitor per project, one thread per accepted
//! control request (demand-driven, never sized from the host) and the joined
//! children of a preparation. Nothing here reads the CPU count.

pub mod bytecode_cache;
pub mod certification;
pub mod child;
pub mod datapaths;
pub mod envpolicy;
pub mod execution_plan;
pub mod fingerprint;
mod source_identity;
pub mod front_door;
pub mod http;
pub mod json;
pub mod lead_audit;
pub mod local_placement;
pub mod lockstatus;
pub mod log;
pub mod log_retention;
pub mod manager;
pub mod native_engine;
pub mod ownership;
pub mod preparation;
pub mod probe;
pub mod process_owner;
pub mod procfs;
pub mod resident;
pub mod resource_policy;
pub mod restart_preparation;
pub mod runtime;
pub mod scratch_retention;
pub mod server_binary;
pub mod timing;
pub mod toml_lite;
