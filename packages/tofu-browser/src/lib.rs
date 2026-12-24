//! Pure-Rust browser domain engine for Tofu (Phase 5 vertical cutover).
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps or concurrency semaphores.

#![forbid(unsafe_code)]

pub mod access;
pub mod bridge;
pub mod cdp_backend;
pub mod cdp_commands;
pub mod cdp_pipe;
pub mod content;
pub mod content_contract;
pub mod dispatch;
pub mod error;
pub mod generated_command_timeouts;
pub mod network_evidence;
pub mod page;
pub mod pdf_print;
pub mod protocol;
pub mod stateful_ops;
pub mod url_util;
pub mod visual_session;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
