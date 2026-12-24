#![recursion_limit = "512"]
//! Rust lifecycle manager: Phase 2 of `docs/RUST_REWRITE_EVIDENCE.md`.
//!
//! Responsibility: own one project's desired/observed server state exactly
//! like `server_manager.LifecycleManager` behind the supervisor HTTP
//! protocol, so `tofu ctl`, the application's restart door and the Android
//! shell talk to it unchanged.
//!
//! Entry points: [`http::serve`] (the `tofu-manager manager` subcommand) and
//! [`manager::LifecycleManager`]. Dependencies: the standard library, libc,
//! serde_json, sha2 and rustls. All lifecycle policy, resource composition,
//! placement, storage contract binding, known-good retention/rollback, and
//! source-bound engine preparation run natively in Rust; only the external
//! preparation and resident host children remain subprocess boundaries
//! ([`preparation`], [`resident`]).
//!
//! Threads: one accept loop, one monitor per project, one thread per accepted
//! control request (demand-driven, never sized from the host) and the joined
//! children of a preparation. Nothing here reads the CPU count.

pub use tofu_process_identity::exec as process_exec;

pub mod certification;
pub mod child;
pub mod datapaths;
pub mod deploy_receipt;
pub mod engine_control;
pub mod envpolicy;
pub mod execution_plan;
pub mod fingerprint;
pub mod flock;
pub mod http;
pub mod json;
pub mod lead_audit;
pub mod local_placement;
pub mod lockstatus;
pub mod log;
pub mod log_retention;
pub mod manager;
pub mod native_engine;
pub mod ownership;
pub mod preparation;
pub mod probe;
pub mod process_owner;
pub mod procfs;
pub mod reload_request;
pub mod resident;
pub mod resource_policy;
pub mod restart_preparation;
pub mod runtime_binaries;
pub mod scratch_retention;
pub mod self_image;
pub mod server_binary;
mod source_identity;
pub mod timing;
pub mod toml_lite;
pub mod win32;

#[cfg(test)]
/// Write `content` to `path` as a `0700` executable — from a CHILD process.
///
/// Not `std::fs::write`. This test binary is multi-threaded, and while one
/// thread holds a descriptor open for writing, another thread's `clone`
/// inherits that descriptor (`ETXTBSY` race under parallel load).
pub(crate) fn write_executable(path: &std::path::Path, content: &str) {
    use std::io::Write as _;
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"cat > "$1" && chmod 700 "$1""#)
        .arg("sh")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(content.as_bytes())
        .unwrap();
    assert!(
        child.wait().unwrap().success(),
        "could not write {path:?} as an executable"
    );
}
