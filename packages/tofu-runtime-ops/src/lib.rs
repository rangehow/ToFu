//! Pure-Rust runtime operations engine for `rootless_vm/`, `serverctl_pkg/`,
//! `lib/desktop/`, and the retired `lib/desktop_dist/` distribution helpers
//! (zero CPython / `libpython`). Desktop packaging itself is native:
//! `scripts/stage_native_bundle.sh` plus `tofu-cli`'s desktop launcher.

#![forbid(unsafe_code)]

pub mod desktop;
pub mod desktop_dist;
pub mod error;
pub mod rootless_vm;
pub mod rpc;
pub mod serverctl;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTOCOL_VERSION: u32 = 1;
