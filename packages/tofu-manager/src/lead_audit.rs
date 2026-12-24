//! Durable lead-audit telemetry re-exported from the leaf owner
//! (`tofu_process_identity::lead_audit`).
//!
//! Re-exported here so `tofu-manager` callers keep their exact module path
//! while `tofu-front-host` appends to the same single stream without depending
//! on the lifecycle supervisor crate.

pub use tofu_process_identity::lead_audit::*;
