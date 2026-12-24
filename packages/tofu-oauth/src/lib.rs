//! Pure-Rust OAuth engine for Tofu (`tofu-oauth`).
//!
//! Zero CPython / `libpython` dependency (`crate-type = ["rlib"]`).
//! Embeddable directly by `tofu-front-host` and `tofu-engine`.

pub mod account_usage;
pub mod accounts;
pub mod antigravity;
pub mod cloaking;
pub mod codex_native;
pub mod error;
pub mod flow_manager;
pub mod json_util;
pub mod jwt;
pub mod opencode;
pub mod pkce;
pub mod plan_usage;
pub mod providers;
pub mod subscriptions;
pub mod token_store;
