//! Resident agent execution core.
//!
//! `src/engine/` owns model rounds, tool effects, settlement, fallback,
//! checkpoints and compaction admission.
//! `packages/tofu-server/src/execution_host/` owns the production
//! start/steer/abort boundary; the resident `tofu-engine` runs this loop.
//!
//! The standalone binary and the wire/replay modules (`canonical`, `reasoning`,
//! `route`, `schema`, `tool_wire`, `call_ids`, `wire`) retain provider and
//! tool-call replay evidence. `docs/RUST_REWRITE_EVIDENCE.md` records what that
//! evidence covers and what it does not.

pub mod call_ids;
pub mod canonical;
pub mod engine;
pub mod engine_cli;
pub mod family;
pub use tofu_core_utils::pyjson;
pub mod reasoning;
pub mod round;
pub mod route;
pub mod schema;
pub mod stream;
pub mod tool_wire;
pub mod tools_catalog;
pub mod wire;

/// The local machine name shared by serving workers and supervisor records.
///
/// Unix reads the kernel hostname (`gethostname`, matching `/proc` and
/// `tofu-manager::procfs::hostname`). Windows uses `COMPUTERNAME` first; it
/// must never prefer a Linux `/proc` path or a shell-provided `HOSTNAME`
/// value whose case may differ from the manager's host identity.
pub fn local_hostname() -> String {
    #[cfg(unix)]
    {
        let mut buffer = [0u8; 256];
        // SAFETY: `buffer` is writable for its full length; `gethostname`
        // NUL-terminates on success.
        if unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len()) } == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            let name = String::from_utf8_lossy(&buffer[..end]).trim().to_owned();
            if !name.is_empty() {
                return name;
            }
        }
        if let Ok(name) = std::env::var("HOSTNAME") {
            let name = name.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
        "localhost".to_owned()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .ok()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "localhost".to_owned())
    }
}
