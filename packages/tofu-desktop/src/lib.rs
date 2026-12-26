//! Native Tofu desktop application launcher, branded loopback splash/recovery
//! shell, and one-click `tofu://pair` Resource Fabric enrollment flow.
//!
//! Separated from `tofu-cli` behind [`DesktopHost`] so desktop/Windows changes
//! compile and test independently without linking `tofu-core-rs`, `tokio`, or
//! unrelated CLI subcommands.

use std::path::{Path, PathBuf};
use tofu_manager::envpolicy::Env;

pub mod join;
pub mod launcher;
pub mod loopback_http;
pub mod shell;

pub(crate) const EMBEDDED_FAVICON_SVG: &str =
    include_str!("../../../static/icons/tofu-welcome.svg");

/// Narrow host callbacks supplied by `tofu-cli` when invoking the packaged
/// desktop launcher or join flow.
pub trait DesktopHost {
    /// Compile-time Tofu application version (from root `VERSION`).
    fn app_version(&self) -> &'static str;

    /// Fallback project-root resolution when neither `TOFU_PROJECT_PATH` nor
    /// executable-adjacent bundle markers match.
    fn resolve_project_root(&self, explicit: Option<&Path>) -> PathBuf;

    /// Initialize the selected native storage authority before starting `tofu-manager`.
    fn initialize_storage(&self, project: &Path, env: &Env) -> Result<(), String>;
}

pub(crate) fn basename_cross_platform(argv0: &str) -> &str {
    argv0
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(argv0)
}

pub(crate) fn strip_exe_suffix(name: &str) -> &str {
    tofu_bytes_util::strip_exe_suffix(name)
}
