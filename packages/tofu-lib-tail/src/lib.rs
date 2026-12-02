//! Pure-Rust domain library sweeping the final 35 `lib/*` subpackages (Phase 5 Wave 13F).

#![forbid(unsafe_code)]

pub mod agent_exec;
pub mod api_sites;
pub mod docs_pdf;
pub mod error;
pub mod limits_auth;
pub mod media_lang;
pub mod pycompat;
pub mod replay_chat;
pub mod rpc;
pub mod runtime_infra;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: &str = "1";
