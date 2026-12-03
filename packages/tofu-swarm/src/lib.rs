//! Pure-Rust multi-agent swarm engine (`tofu-swarm`).
//!
//! Zero CPython / libpython linkage. Exposes modular pure-Rust `rlib` engines
//! for direct embedding in `tofu-front-host` / `tofu-engine`, plus a persistent
//! JSON-lines RPC daemon (`tofu-swarm-cli`).

pub mod artifact_store;
pub mod contracts;
pub mod dag;
pub mod execution;
#[cfg(feature = "harness-store")]
pub mod harness_store;
pub mod lifecycle_core;
pub mod messages;
pub mod orchestrator_core;
pub mod presentation;
pub mod recovery;
pub mod registry;
pub mod result_format;
pub mod rpc;
pub mod snapshot;
