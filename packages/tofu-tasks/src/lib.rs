//! Pure task-domain helpers shared across the Tofu engine, front host,
//! orchestration runtime, and server composition crates.

#![forbid(unsafe_code)]

mod util;

pub mod background;
pub mod compaction_payload;
pub mod external_runtime;
pub mod message_builder;
pub mod mode_identity;
pub mod segments;
pub mod snapshot_replay;
pub mod tool_display;
pub mod wire_inspector;
