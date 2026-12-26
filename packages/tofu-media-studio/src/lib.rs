//! Pure-Rust media studio engine for slides and motion-video production.
//!
//! Standalone crate (`[workspace]`, `#![forbid(unsafe_code)]`, zero `libpython`).

#![forbid(unsafe_code)]

pub mod common;
pub mod generation;
pub mod motion;
pub mod replay_policy;
pub mod slides;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
