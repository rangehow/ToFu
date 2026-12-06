//! First-party mixed-domain modules that do not yet have a narrower owner:
//! agent loop, task replay, PDF relayout/translate, image generation, document
//! parsing, transcription, chat, site packs, model profiles, acceptance, proof
//! and desktop wire.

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
