#![forbid(unsafe_code)]
//! Pure-Rust server platform domain engine for Tofu (Phase 5 Wave 13B).
//!
//! Covers six domains in a single standalone crate (`rlib` +
//! `tofu-server-platform-cli`) with zero `libpython` linkage,
//! `#![forbid(unsafe_code)]`, and zero CPU/RAM-sized execution caps:
//! - `server`
//! - `http_transport`
//! - `logging_pkg`
//! - `production`
//! - `local_serve`
//! - `runtime`

pub mod error;
pub mod http_transport;
pub mod local_serve;
pub mod logging_pkg;
pub mod production;
pub mod rpc;
pub mod runtime;
pub mod server;
