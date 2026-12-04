//! Pure-Rust browser domain engine for Tofu (Phase 5 vertical cutover).
//!
//! Zero CPython / `libpython` linkage, `#![forbid(unsafe_code)]`, and zero
//! hardware-derived worker caps or concurrency semaphores.

#![forbid(unsafe_code)]

pub mod access;
pub mod bridge;
pub mod adapters_workflows;
pub mod advanced;
pub mod authenticated_read;
pub mod availability;
pub mod content;
pub mod content_contract;
pub mod cookie_capture;
pub mod data_islands;
pub mod devtools;
pub mod dispatch;
pub mod display;
pub mod download_target;
pub mod element_receipt;
pub mod error;
pub mod fetch;
pub mod file_transfer;
pub mod handlers;
pub mod log_safety;
pub mod media;
pub mod network_evidence;
pub mod page;
pub mod presentation;
pub mod pdf_print;
pub mod preview;
pub mod protocol;
pub mod read_pipeline;
pub mod research;
pub mod resolve;
pub mod rpc;
pub mod site_observations;
pub mod stateful_ops;
pub mod tab_titles;
pub mod url_util;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
