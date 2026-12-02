//! Pure-Rust runtime operations engine for `rootless_vm/`, `serverctl_pkg/`,
//! `lib/desktop/`, and `lib/desktop_dist/` (zero CPython / `libpython`).

#![forbid(unsafe_code)]

pub mod desktop;
pub mod desktop_dist;
pub mod error;
pub mod rootless_vm;
pub mod rpc;
pub mod serverctl;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
