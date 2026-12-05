//! Standalone Rust binary catalog, deterministic discovery, inventory, and
//! Unix `exec` dispatch for unified `tofu <subcommand>` entrypoints.
//!
//! Search order (fail-closed if no executable is found):
//! 1. Sibling binary next to `std::env::current_exe()`
//! 2. Repository `target/release/<binary>`, then `target/debug/<binary>`
//! 3. Standalone package `target/release/<binary>`, then `target/debug/<binary>`
//! 4. `PATH` entries

use serde_json::{json, Value};
use std::ffi::OsStr;
use std::fmt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BinarySpec {
    pub binary: &'static str,
    pub subcommand: Option<&'static str>,
    pub package: &'static str,
    pub package_dirs: &'static [&'static str],
    pub build_hint: &'static str,
    pub description: &'static str,
    pub in_process_via_tofu: bool,
}

/// Canonical inventory of Tofu's Rust binaries and unified `tofu` subcommands.
pub const BINARY_CATALOG: &[BinarySpec] = &[
    BinarySpec {
        binary: "tofu-manager",
        subcommand: Some("manager"),
        package: "packages/tofu-manager",
        package_dirs: &[],
        build_hint: "cargo build --release -p tofu-manager",
        description: "Lifecycle supervisor & manager HTTP door (runs in-process via `tofu manager`)",
        in_process_via_tofu: true,
    },
    BinarySpec {
        binary: "tofu-server",
        subcommand: Some("serve"),
        package: "packages/tofu-server",
        package_dirs: &["packages/tofu-server"],
        build_hint: "cargo build --release --manifest-path packages/tofu-server/Cargo.toml",
        description: "Rust HTTP/API server composition (front host, storage-backed routes, native execution)",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-front-host",
        subcommand: Some("front-host"),
        package: "packages/tofu-front-rs",
        package_dirs: &["packages/tofu-front-rs", "packages/tofu-front-rs/host"],
        build_hint: "cargo build --release --manifest-path packages/tofu-front-rs/Cargo.toml -p tofu-front-host",
        description: "Rust HTTP/SSE/WebSocket front-door server (front-door topology only)",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-engine",
        subcommand: Some("engine"),
        package: "packages/tofu-core-rs",
        package_dirs: &["packages/tofu-core-rs"],
        build_hint: "cargo build --release --manifest-path packages/tofu-core-rs/Cargo.toml --bin tofu-engine",
        description: "Rust agent round execution engine",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-db",
        subcommand: Some("db"),
        package: "packages/tofu-db",
        package_dirs: &["packages/tofu-db"],
        build_hint: "cargo build --release --manifest-path packages/tofu-db/Cargo.toml",
        description: "Native TofuDB storage engine",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-sql-authority",
        subcommand: Some("sql-authority"),
        package: "packages/tofu-sql-authority",
        package_dirs: &["packages/tofu-sql-authority"],
        build_hint: "cargo build --release --manifest-path packages/tofu-sql-authority/Cargo.toml",
        description: "Rust SQLite/PostgreSQL storage authority sidecar",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-node",
        subcommand: Some("node"),
        package: "packages/tofu-node",
        package_dirs: &["packages/tofu-node"],
        build_hint: "cargo build --release --manifest-path packages/tofu-node/Cargo.toml --bin tofu-node",
        description: "Peer node daemon & pairing runtime",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-mcp-host",
        subcommand: Some("mcp-host"),
        package: "packages/tofu-mcp",
        package_dirs: &["packages/tofu-mcp"],
        build_hint: "cargo build --release --manifest-path packages/tofu-mcp/Cargo.toml --bin tofu-mcp-host",
        description: "Rust MCP client host",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-project-cli",
        subcommand: Some("project"),
        package: "packages/tofu-project",
        package_dirs: &["packages/tofu-project"],
        build_hint: "cargo build --locked --release --manifest-path packages/tofu-project/Cargo.toml --bin tofu-project-cli",
        description: "Native project folder preparation and Git workspace operations",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-channel-stdio-link",
        subcommand: Some("channel-stdio-link"),
        package: "packages/tofu-channel-stdio",
        package_dirs: &["packages/tofu-channel-stdio"],
        build_hint: "cargo build --release --manifest-path packages/tofu-channel-stdio/Cargo.toml --bin tofu-channel-stdio-link",
        description: "Rust stdio channel bridge",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-agent-runtime",
        subcommand: Some("agent-runtime"),
        package: "packages/tofu-agent-runtime",
        package_dirs: &[],
        build_hint: "cargo build --release -p tofu-agent-runtime",
        description: "External agent runtime & vendor CLI adapter",
        in_process_via_tofu: false,
    },
    BinarySpec {
        binary: "tofu-fabric",
        subcommand: Some("fabric"),
        package: "packages/tofu-resource-fabric",
        package_dirs: &[],
        build_hint: "cargo build --release -p tofu-resource-fabric",
        description: "Resource Fabric 2.0 placement & node graph CLI",
        in_process_via_tofu: false,
    },
];

/// Look up a dispatched (out-of-process) subcommand by name.
pub fn find_dispatched_subcommand(subcommand: &str) -> Option<&'static BinarySpec> {
    BINARY_CATALOG
        .iter()
        .find(|spec| !spec.in_process_via_tofu && spec.subcommand == Some(subcommand))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedBinary {
    pub path: PathBuf,
    pub source: &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingBinaryError {
    pub subcommand: String,
    pub binary: String,
    pub package: String,
    pub build_hint: String,
    pub searched: Vec<PathBuf>,
}

impl fmt::Display for MissingBinaryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "cannot run `tofu {}`: required binary `{}` (from {}) was not found.",
            self.subcommand, self.binary, self.package
        )?;
        if !self.searched.is_empty() {
            writeln!(f, "Searched:")?;
            for path in &self.searched {
                writeln!(f, "  - {}", path.display())?;
            }
        }
        write!(f, "Build it with: {}", self.build_hint)
    }
}

impl std::error::Error for MissingBinaryError {}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

/// Deterministic binary resolution with injectable roots/PATH for unit testing.
pub fn resolve_binary_with(
    spec: &BinarySpec,
    exe_dir: Option<&Path>,
    project_root: Option<&Path>,
    path_env: Option<&OsStr>,
    manager_override: Option<&Path>,
) -> Result<ResolvedBinary, MissingBinaryError> {
    let mut searched = Vec::new();
    let mut check = |candidate: PathBuf, source: &'static str| -> Option<ResolvedBinary> {
        if !searched.contains(&candidate) {
            searched.push(candidate.clone());
        }
        if is_executable_file(&candidate) {
            Some(ResolvedBinary {
                path: candidate,
                source,
            })
        } else {
            None
        }
    };

    if spec.binary == "tofu-manager" {
        if let Some(explicit) = manager_override {
            if let Some(found) = check(explicit.to_path_buf(), "env") {
                return Ok(found);
            }
        }
    }

    if let Some(dir) = exe_dir {
        if let Some(found) = check(dir.join(spec.binary), "sibling") {
            return Ok(found);
        }
    }

    if let Some(root) = project_root {
        if let Some(found) = check(
            root.join("target/release").join(spec.binary),
            "repo-release",
        ) {
            return Ok(found);
        }
        if let Some(found) = check(root.join("target/debug").join(spec.binary), "repo-debug") {
            return Ok(found);
        }
        for pkg_dir in spec.package_dirs {
            if let Some(found) = check(
                root.join(pkg_dir).join("target/release").join(spec.binary),
                "package-release",
            ) {
                return Ok(found);
            }
            if let Some(found) = check(
                root.join(pkg_dir).join("target/debug").join(spec.binary),
                "package-debug",
            ) {
                return Ok(found);
            }
        }
    }

    if let Some(paths) = path_env {
        for entry in std::env::split_paths(paths) {
            if entry.as_os_str().is_empty() {
                continue;
            }
            let candidate = entry.join(spec.binary);
            if is_executable_file(&candidate) {
                return Ok(ResolvedBinary {
                    path: candidate,
                    source: "path",
                });
            }
        }
    }

    Err(MissingBinaryError {
        subcommand: spec.subcommand.unwrap_or(spec.binary).to_owned(),
        binary: spec.binary.to_owned(),
        package: spec.package.to_owned(),
        build_hint: spec.build_hint.to_owned(),
        searched,
    })
}

/// Resolve `spec` using the current process's executable directory, optional
/// `project_root`, `TOFU_MANAGER_BINARY` (for `tofu-manager`), and `PATH`.
pub fn resolve_binary(
    spec: &BinarySpec,
    project_root: Option<&Path>,
) -> Result<ResolvedBinary, MissingBinaryError> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    let path_env = std::env::var_os("PATH");
    let manager_override = if spec.binary == "tofu-manager" {
        std::env::var_os("TOFU_MANAGER_BINARY")
            .filter(|val| !val.is_empty() && val != "python")
            .map(PathBuf::from)
    } else {
        None
    };
    resolve_binary_with(
        spec,
        exe_dir.as_deref(),
        project_root,
        path_env.as_deref(),
        manager_override.as_deref(),
    )
}

/// Replace the current process with the resolved standalone binary on Unix.
///
/// Only returns on error (missing binary or `execve` failure).
pub fn exec_dispatched(
    spec: &BinarySpec,
    forwarded_args: &[String],
    project_root: Option<&Path>,
) -> Result<(), String> {
    let resolved = resolve_binary(spec, project_root).map_err(|err| err.to_string())?;
    exec_path(&resolved.path, forwarded_args)
}

/// Execute `binary` in place via Unix `CommandExt::exec`.
pub fn exec_path(binary: &Path, forwarded_args: &[String]) -> Result<(), String> {
    use std::os::unix::process::CommandExt;
    let err = Command::new(binary).args(forwarded_args).exec();
    Err(format!("failed to exec {}: {err}", binary.display()))
}

/// Structured inventory of `tofu` itself plus every Tofu Rust binary.
pub fn binary_inventory(project_root: Option<&Path>) -> Vec<Value> {
    let mut rows = Vec::with_capacity(BINARY_CATALOG.len() + 1);
    let self_exe = std::env::current_exe().ok();
    rows.push(json!({
        "name": "tofu",
        "subcommand": null,
        "package": "packages/tofu-cli",
        "found": self_exe.is_some(),
        "path": self_exe.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "source": if self_exe.is_some() { Value::String("self".into()) } else { Value::Null },
        "inProcess": true,
    }));
    for spec in BINARY_CATALOG {
        match resolve_binary(spec, project_root) {
            Ok(resolved) => rows.push(json!({
                "name": spec.binary,
                "subcommand": spec.subcommand,
                "package": spec.package,
                "found": true,
                "path": resolved.path.to_string_lossy(),
                "source": resolved.source,
                "inProcess": spec.in_process_via_tofu,
            })),
            Err(_) => rows.push(json!({
                "name": spec.binary,
                "subcommand": spec.subcommand,
                "package": spec.package,
                "found": false,
                "path": null,
                "source": null,
                "inProcess": spec.in_process_via_tofu,
            })),
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch_dir(label: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-cli-dispatch-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_exec(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn sibling_beats_repo_release_beats_path() {
        let root = scratch_dir("precedence");
        let exe_dir = root.join("bin");
        let path_dir = root.join("path");
        let spec = find_dispatched_subcommand("serve").unwrap();

        let path_bin = path_dir.join("tofu-server");
        make_exec(&path_bin);
        let r1 = resolve_binary_with(
            spec,
            Some(&exe_dir),
            Some(&root),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(r1.source, "path");
        assert_eq!(r1.path, path_bin);

        let pkg_bin = root.join("packages/tofu-server/target/release/tofu-server");
        make_exec(&pkg_bin);
        let r2 = resolve_binary_with(
            spec,
            Some(&exe_dir),
            Some(&root),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(r2.source, "package-release");
        assert_eq!(r2.path, pkg_bin);

        let release_bin = root.join("target/release/tofu-server");
        make_exec(&release_bin);
        let r3 = resolve_binary_with(
            spec,
            Some(&exe_dir),
            Some(&root),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(r3.source, "repo-release");
        assert_eq!(r3.path, release_bin);

        let sibling_bin = exe_dir.join("tofu-server");
        make_exec(&sibling_bin);
        let r4 = resolve_binary_with(
            spec,
            Some(&exe_dir),
            Some(&root),
            Some(path_dir.as_os_str()),
            None,
        )
        .unwrap();
        assert_eq!(r4.source, "sibling");
        assert_eq!(r4.path, sibling_bin);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_binary_fails_closed_with_actionable_error() {
        let root = scratch_dir("missing");
        let spec = find_dispatched_subcommand("db").unwrap();
        let err = resolve_binary_with(
            spec,
            Some(&root.join("empty-bin")),
            Some(&root),
            Some(OsStr::new("")),
            None,
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("tofu db"), "{msg}");
        assert!(msg.contains("tofu-db"), "{msg}");
        assert!(msg.contains("packages/tofu-db"), "{msg}");
        assert!(!err.searched.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn all_dispatched_subcommands_are_registered() {
        for name in [
            "serve",
            "front-host",
            "engine",
            "db",
            "sql-authority",
            "node",
            "mcp-host",
            "channel-stdio-link",
            "agent-runtime",
            "fabric",
        ] {
            assert!(
                find_dispatched_subcommand(name).is_some(),
                "missing dispatched subcommand {name}"
            );
        }
        // `manager` runs in-process, never out-of-process.
        assert!(find_dispatched_subcommand("manager").is_none());
    }
}
