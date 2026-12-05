//! Pure-Rust LLM dispatch domain, slot scoring, contention, retry, cache-settle,
//! quota-watch, discovery, catalog sync, and persistent JSON-lines RPC engine.
//!
//! Standalone `rlib` embeddable directly by `tofu-core-rs` / `tofu-engine`
//! with zero `libpython` linkage.

pub mod cache_settle;
pub mod catalog_sync;
pub mod config;
pub mod contention;
pub mod context_policy;
pub mod conv_affinity;
pub mod discovery;
pub mod dispatch_loop;
pub mod dispatch_policy;
pub mod dispatcher;
pub mod ephemeral;
pub mod failure_policy;
pub mod model_policy;
pub mod outage;
pub mod provider_face;
pub mod quota_recovery;
pub mod quota_watch;
pub mod retry_i18n;
pub mod retry_state;
pub mod rpc;
pub mod slot;
pub mod slot_pool;
pub mod url;

