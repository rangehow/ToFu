//! Pure-Rust knowledge studio engine for Tofu (Phase 5 vertical cutover).
//!
//! Covers `translate`, `skills`, `knowledge`, `daily_report`, and `optimizer`.
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps or concurrency semaphores.

#![forbid(unsafe_code)]

pub mod daily_report;
pub mod error;
pub mod knowledge;
pub mod optimizer;
pub mod rpc;
pub mod skills;
pub mod translate;
pub mod util;
pub mod zip_util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
