//! Pure-Rust media studio engine for slides and motion-video production.
//!
//! Standalone crate (`[workspace]`, `#![forbid(unsafe_code)]`, zero `libpython`).

#![forbid(unsafe_code)]

pub mod common;
pub mod motion;
pub mod rpc;
pub mod slides;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
