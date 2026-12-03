#![forbid(unsafe_code)]
//! Standalone pure-Rust domain engine for `tofu-ops-tools` (Phase 5 Wave 14A).
//!
//! Covers:
//! - `tofu_db`: storage.v2 wire codec, CRC32C, framing, auth tokens, response validation
//! - `tofu_workers`: JSON frame spool validation/encoding/chunking helpers
//! - `desktop`: theme palettes, launcher/install/autostart/role-window/DPI/i18n domain logic
//! - `android`: ELF/deb/pins/payload/rootfs/tree/report/proot/release validation logic
//! - `environments`: environment specs, compute catalog, docker/job/mcp/schema/service logic
//! - `overleaf_mcp`: export/writes/git operations/workspace/receipts/transport/contract logic
//! - `scripts`: pure-logic repository tooling, audits, migrations, metrics, certification, benchmarks

pub mod android;
pub mod desktop;
pub mod environments;
pub mod error;
pub mod overleaf_mcp;
pub mod rpc;
pub mod scripts;
pub mod tofu_db;
pub mod tofu_workers;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: &str = "1";
