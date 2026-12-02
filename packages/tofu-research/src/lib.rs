//! Pure-Rust research and longform document engine for Tofu (Phase 5 vertical cutover).
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps or concurrency semaphores.

#![forbid(unsafe_code)]

pub mod decimal_util;
pub mod error;
pub mod json_util;
pub mod longform;
pub mod research;
pub mod rpc;
pub mod zip_util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
