//! Pure-Rust domain operations for `rootless_vm/` native preflight.

pub mod common;
pub mod host_paths;
#[cfg(target_os = "linux")]
pub mod native_preflight;
pub mod qemu;
