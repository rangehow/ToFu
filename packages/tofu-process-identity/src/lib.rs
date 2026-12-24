//! Kernel process identity, quiescence checks, and durable lead-audit stream
//! shared across storage authorities, supervisor, and front-door crates.

pub mod checkpoint_writer;
pub mod exec;
pub mod lead_audit;
pub mod path_reference;
