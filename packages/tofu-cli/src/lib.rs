#![recursion_limit = "256"]
//! Unified single `tofu` CLI binary (`packages/tofu-cli`).
//!
//! Responsibility: provide one canonical Rust entrypoint across Tofu's
//! lifecycle manager, control plane, health diagnostics, and standalone
//! Rust subsystem binaries (`docs/RUST_REWRITE_EVIDENCE.md`):
//!
//! - `tofu manager ...` — in-process `tofu-manager` lifecycle supervisor (zero fork)
//! - `tofu ctl <start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle|prepare-frontend> ...`
//!   — native Rust replacement for `tofu ctl` over loopback HTTP and the
//!   artifact preflight the lifecycle manager runs before a replacement
//! - `tofu doctor ...` — native Rust replacement for `tofu ctl doctor`
//! - `tofu healthcheck ...` — native Rust replacement for `healthcheck` (default & `--runtime`)
//! - `tofu bootstrap ...` — native Rust foreground server launcher
//! - `tofu install <source|exec> ...` — native Rust source installer & bounded command tooling
//! - `tofu status-page ...` — loopback-only bootstrap SSE status page and API configuration form
//! - `tofu version [--json]` — root `VERSION` + Rust binary inventory
//! - `tofu <serve|engine|db|sql-authority|node|mcp-host|project|fabric> ...`
//!   — deterministic sibling -> repo target -> `PATH` discovery + Unix `exec`

pub mod acp_serve;
pub mod approval;
pub mod bootstrap;
pub mod bootstrap_install;
pub mod bootstrap_providers;
pub mod bootstrap_status;
pub mod bounded_exec;
pub mod browser_cmd;
pub mod catalog_bundle;
pub mod companion;
pub mod conv;
pub mod ctl;
pub use tofu_desktop::join as desktop_join;
pub use tofu_desktop::launcher as desktop_launcher;
pub use tofu_desktop::shell as desktop_shell;
pub mod dispatch;
pub mod doctor;
pub mod frontend_artifact;
pub mod healthcheck;
pub mod http_client;
pub mod keys;
pub mod login_url;
pub mod maintenance;
pub mod manager_cmd;
pub mod mcp_serve;
pub mod plugin;
pub mod prepare;
pub mod project_memory;
pub mod python_wheels;
pub mod runtime_repair;
pub mod support_bundle;
pub mod update;
pub mod webhooks;

#[cfg(not(unix))]
use rustix as _;

use crate::ctl::CtlConfig;
use crate::doctor::DoctorMode;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tofu_manager::json::python_pretty;

/// Compile-time application version embedded from repository root `VERSION` by `build.rs`.
pub const BUILTIN_APP_VERSION: &str = env!("TOFU_APP_VERSION");

fn looks_like_tofu_root(dir: &Path) -> bool {
    (dir.join("Cargo.toml").is_file()
        && (dir
            .join("packages")
            .join("tofu-server")
            .join("Cargo.toml")
            .is_file()
            || dir.join("VERSION").is_file()))
        || dir.join("release-slot.json").is_file()
        || dir.join(".tofu-release-state.json").is_file()
        || dir.join("current").join("release-slot.json").is_file()
        || dir.join(".tofu-prebuilt").is_file()
        || (dir.join("VERSION").is_file()
            && dir
                .join("static")
                .join("vite")
                .join("manifest.json")
                .is_file())
}

fn find_root_upward(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if looks_like_tofu_root(dir) {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

/// Resolve the active Tofu project/repository root deterministically.
pub fn resolve_project_root(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return tofu_manager::win32::canonical_path(path);
    }
    if let Ok(env_path) = std::env::var("TOFU_PROJECT_PATH") {
        let trimmed = env_path.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            return tofu_manager::win32::canonical_path(&path);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cwd = tofu_manager::win32::normalize_path(cwd);
        if let Some(found) = find_root_upward(&cwd) {
            return tofu_manager::win32::canonical_path(&found);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let exe = tofu_manager::win32::normalize_path(exe);
        if let Some(parent) = exe.parent() {
            if let Some(found) = find_root_upward(parent) {
                return tofu_manager::win32::canonical_path(&found);
            }
        }
    }
    std::env::current_dir()
        .map(tofu_manager::win32::normalize_path)
        .unwrap_or_else(|_| PathBuf::from("."))
}

/// Read live `<project_root>/VERSION` if present, else the compile-time root `VERSION`.
pub fn resolve_version(project_root: Option<&Path>) -> String {
    if let Some(root) = project_root {
        if let Ok(text) = std::fs::read_to_string(root.join("VERSION")) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    BUILTIN_APP_VERSION.to_owned()
}

/// Build the structured `tofu version --json` payload.
pub fn build_version_payload(project_root: &Path) -> Value {
    let canonical = tofu_manager::win32::canonical_path(project_root);
    let version = resolve_version(Some(&canonical));
    let binaries = dispatch::binary_inventory(Some(&canonical));
    let found = binaries
        .iter()
        .filter(|entry| entry.get("found") == Some(&Value::Bool(true)))
        .count();
    json!({
        "binary": "tofu",
        "crate": "tofu-cli",
        "crateVersion": env!("CARGO_PKG_VERSION"),
        "version": version,
        "builtinVersion": BUILTIN_APP_VERSION,
        "projectPath": canonical.to_string_lossy(),
        "supervisorVersion": tofu_manager::fingerprint::SUPERVISOR_VERSION,
        "supervisorProtocolVersion": tofu_manager::fingerprint::SUPERVISOR_PROTOCOL_VERSION,
        "binaries": binaries,
        "binariesFound": found,
        "binariesTotal": binaries.len(),
    })
}

fn cmd_version(args: &[String]) -> i32 {
    let mut json_output = false;
    let mut explicit_project: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--project" => {
                let Some(val) = args.get(i + 1) else {
                    eprintln!("error: --project requires a path");
                    return 2;
                };
                explicit_project = Some(PathBuf::from(val));
                i += 2;
            }
            s if s.starts_with("--project=") => {
                explicit_project = Some(PathBuf::from(&s["--project=".len()..]));
                i += 1;
            }
            "-h" | "--help" => {
                println!("Usage: tofu version [--project PATH] [--json]");
                return 0;
            }
            other => {
                eprintln!("error: unknown option `{other}` for `tofu version`");
                return 2;
            }
        }
    }

    let root = resolve_project_root(explicit_project.as_deref());
    let payload = build_version_payload(&root);
    if json_output {
        println!("{}", python_pretty(&payload));
    } else {
        println!(
            "tofu {} (supervisor protocol v{}, {}/{} Rust binaries available)",
            payload["version"].as_str().unwrap_or(BUILTIN_APP_VERSION),
            payload["supervisorProtocolVersion"].as_u64().unwrap_or(1),
            payload["binariesFound"].as_u64().unwrap_or(0),
            payload["binariesTotal"].as_u64().unwrap_or(0),
        );
        if let Some(items) = payload["binaries"].as_array() {
            for item in items {
                let name = item["name"].as_str().unwrap_or("");
                let status = if item["found"].as_bool().unwrap_or(false) {
                    "ok"
                } else {
                    "missing"
                };
                let extra = item["path"]
                    .as_str()
                    .map(|p| format!(" -> {p}"))
                    .unwrap_or_default();
                println!("  [{status:7}] {name}{extra}");
            }
        }
    }
    0
}

fn run_top_level_doctor(args: &[String]) -> i32 {
    // Route through `ctl` flag parsing so `--project`, `--supervisor-port`,
    // `--supervisor-host`, `--port`, `--front-port`, `--timeout`, `--json`
    // work identically on `tofu doctor` and `tofu ctl doctor`.
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push("doctor".into());
    forwarded.extend(args.iter().cloned());
    if args.len() == 1 && matches!(args[0].as_str(), "-h" | "--help") {
        let cfg = CtlConfig::from_environment();
        return ctl::cmd_doctor_like(&cfg, args, DoctorMode::Doctor);
    }
    ctl::run(&forwarded)
}

fn print_top_usage() {
    println!(
        "\
tofu {BUILTIN_APP_VERSION} — unified Tofu CLI

Usage: tofu <COMMAND> [ARGS...]

Core commands:
  run                  Run standalone headless coding agent (zero daemon/DB; JSONL + ATIF)
  chat                 Interactive streaming terminal coding REPL (/model, /tree, /fork, /plan, /mcp, /hooks, /compact)
  browser <ACTION>     Direct headless Chromium CLI (persistent profile default, --ephemeral, Shadow DOM, batch forms, OpenReview)
  acp                  Native JSON-RPC 2.0 ACP v1 IDE server over stdio (Zed, JetBrains, Neovim, VS Code)
  manager              Run the Rust lifecycle manager in-process
  ctl <ACTION>         Control the lifecycle manager (start|stop|restart|status|reload|logs|health|doctor|ensure|install-recovery|login-url|support-bundle|inspect-conversation|inspect-llm)
  companion <ACTION>   Daily-driver desktop companion (status|autostart|health|restart|logs|update|quick-ask|clipboard-to-chat|screen-to-chat|hotkey)
  conv <ACTION>        Supervise owned conversations (snapshot|list|tail|create|send|steer|answer|resume|stop|watch)
  inspect-conversation Read one conversation and its matching log evidence (alias of `tofu ctl inspect-conversation`)
  inspect-llm          Audit outbound LLM calls by model/provider/caller and inspect routing provenance (alias of `tofu ctl inspect-llm`)
  doctor               Read-only server, lock, storage-lease, and Rust binary diagnostics
  maintenance <ACTION> Unified ResourceClass::Retention hygiene reclamation (prune [--dry-run|--apply])
  healthcheck          Project checkout audit or live `--runtime` health probe
  bootstrap            Foreground native server launcher with SIGKILL watchdog & status page
  install <ACTION>     Native source installer & bounded execution tooling (source|exec)
  update [ACTION]      Signed remote release updater, background staging, rollback & key tools (check|apply|stage|rollback|status|keygen|sign|verify)
  license <ACTION>     Offline commercial license vault & verifier (init|status|mint|renew|deliver|refund|revoke|list|export-csv|verify|build-info)
  catalog-bundle       Build, Ed25519-sign, and verify cloud model catalog hot-update bundles (build|sign|verify|keygen)
  project-memory       Manage portable repo-native .tofu/memory/ (status|list|check|export|import|init-agents-link|mcp)
  status-page          Loopback-only bootstrap SSE status page and API configuration form
  version              Print Tofu version and compiled Rust binary inventory

Dispatched Rust subsystem binaries:
  serve                tofu-server              (Rust HTTP/API server composition)
  engine               tofu-engine              (Rust agent execution engine)
  db                   tofu-db                  (Native TofuDB storage engine)
  sql-authority        tofu-sql-authority       (Rust SQL storage authority)
  node                 tofu-node                (Peer node daemon)
  mcp-host             tofu-mcp-host            (Rust MCP client host)
  project              tofu-project-cli         (Project folder and Git workspace operations)
  fabric               tofu-fabric              (Resource Fabric 2.0 CLI)"
    );
}

pub(crate) fn strip_exe_suffix(name: &str) -> &str {
    tofu_bytes_util::strip_exe_suffix(name)
}

pub(crate) fn basename_cross_platform(argv0: &str) -> &str {
    argv0
        .rsplit(['/', '\\'])
        .next()
        .filter(|part| !part.is_empty())
        .unwrap_or(argv0)
}

fn invoked_as_manager(argv0: &str) -> bool {
    let base = basename_cross_platform(argv0);
    strip_exe_suffix(base).eq_ignore_ascii_case("tofu-manager")
}

struct CliDesktopHost;

impl tofu_desktop::DesktopHost for CliDesktopHost {
    fn app_version(&self) -> &'static str {
        BUILTIN_APP_VERSION
    }

    fn resolve_project_root(&self, explicit: Option<&Path>) -> PathBuf {
        resolve_project_root(explicit)
    }

    fn initialize_storage(
        &self,
        project: &Path,
        env: &tofu_manager::envpolicy::Env,
    ) -> Result<(), String> {
        bootstrap_install::native_source::initialize_storage(project, env, None)
    }
}

/// Top-level `tofu` CLI dispatcher.
pub fn run(args: &[String]) -> i32 {
    let desktop_host = CliDesktopHost;
    // Deduplicated prebuilt bundles (Windows portable ZIPs) store each unique
    // binary once and record multicall aliases in `bin/hardlinks.tsv`. Run this
    // before dispatch (including `--help`/`--version`) so `Tofu.exe --help` and
    // installer preflights leave `bin/*.exe` ready for every sibling consumer.
    let hardlink_err = desktop_launcher::ensure_bundle_hardlinks_for_current_exe().err();
    if args.first().is_some_and(|argv0| invoked_as_manager(argv0)) {
        if let Some(err) = hardlink_err {
            eprintln!("[tofu] warning: {err}");
        }
        return manager_cmd::run(args, &args[1..]);
    }
    if args
        .first()
        .is_some_and(|argv0| desktop_launcher::invoked_as_desktop(argv0))
    {
        // Custom URL protocol activation (`tofu://pair?link=...`) from a web
        // browser routes directly into the native desktop Resource Fabric join
        // confirmation flow without fighting the desktop single-instance lock.
        if let Some(first_arg) = args.get(1) {
            if desktop_join::is_tofu_uri(first_arg) {
                return desktop_join::run_join_flow(&desktop_host, first_arg, None, None, false);
            }
        }
        // Bare `Tofu` and launcher flags start the app; an explicit CLI
        // subcommand such as `Tofu ctl status` keeps the normal dispatcher.
        let rest = match args.get(1).map(String::as_str) {
            None => Some(&args[1..]),
            Some("desktop") => Some(&args[2..]),
            Some(flag) if flag.starts_with('-') => Some(&args[1..]),
            Some(_) => None,
        };
        if let Some(rest) = rest {
            return desktop_launcher::run(rest, &desktop_host);
        }
    }
    if let Some(err) = hardlink_err {
        eprintln!("[tofu] warning: {err}");
    }
    let Some(command) = args.get(1).map(String::as_str) else {
        print_top_usage();
        return 0;
    };
    let rest = &args[2..];

    match command {
        "-h" | "--help" | "help" => {
            print_top_usage();
            0
        }
        "-V" | "--version" | "version" => cmd_version(rest),
        "run" => tofu_core_rs::engine::headless_cli::run_headless_cli_code(rest),
        "chat" => tofu_core_rs::engine::headless_cli::run_chat_cli_code(rest),
        "browser" => browser_cmd::run(rest),
        "desktop" => desktop_launcher::run(rest, &desktop_host),
        "acp" => acp_serve::run(rest),
        "manager" => manager_cmd::run(args, rest),
        "ctl" => ctl::run(rest),
        "companion" => companion::run(rest),
        "conv" => conv::run(rest),
        "mcp-serve" => mcp_serve::run(rest),
        "keys" => keys::run(rest),
        "license" => {
            let Some(spec) = dispatch::find_dispatched_subcommand("serve") else {
                eprintln!("error: `tofu-server` dispatch specification is missing");
                return 127;
            };
            let project = resolve_project_root(None);
            let mut forwarded = Vec::with_capacity(rest.len() + 1);
            forwarded.push("license".to_owned());
            forwarded.extend(rest.iter().cloned());
            match dispatch::exec_dispatched(spec, &forwarded, Some(&project)) {
                Ok(()) => 0,
                Err(message) => {
                    eprintln!("{message}");
                    127
                }
            }
        }
        "webhooks" => webhooks::run(rest),
        "plugin" => plugin::run(rest),
        "inspect-conversation" => ctl::run(&args[1..]),
        "inspect-llm" => ctl::run(&args[1..]),
        "doctor" => run_top_level_doctor(rest),
        "maintenance" => maintenance::run(rest),
        "healthcheck" => healthcheck::run(rest),
        "bootstrap" => bootstrap::run(rest),
        "install" => bootstrap_install::run_cli(rest),
        "update" => update::run_cli(rest),
        "catalog-bundle" => catalog_bundle::run_cli(rest),
        "project-memory" => project_memory::run(rest),
        "repair" => runtime_repair::run_cli(rest),
        "status-page" => bootstrap_status::run_cli(rest),
        other => {
            if let Some(spec) = dispatch::find_dispatched_subcommand(other) {
                let project = resolve_project_root(None);
                match dispatch::exec_dispatched(spec, rest, Some(&project)) {
                    Ok(()) => 0,
                    Err(message) => {
                        eprintln!("{message}");
                        127
                    }
                }
            } else {
                eprintln!("error: unknown command `{other}`\n");
                print_top_usage();
                2
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn looks_like_tofu_root_checks_rust_markers_and_ignores_deleted_server_py() {
        let base = std::env::temp_dir().join(format!("tofu-cli-root-check-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);

        let rust_repo = base.join("rust-repo");
        fs::create_dir_all(rust_repo.join("packages/tofu-server")).unwrap();
        fs::write(rust_repo.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(
            rust_repo.join("packages/tofu-server/Cargo.toml"),
            "[package]\n",
        )
        .unwrap();
        assert!(looks_like_tofu_root(&rust_repo));

        let synthetic = base.join("synthetic");
        fs::create_dir_all(&synthetic).unwrap();
        fs::write(synthetic.join("Cargo.toml"), "[workspace]\n").unwrap();
        fs::write(synthetic.join("VERSION"), "0.20.0\n").unwrap();
        assert!(looks_like_tofu_root(&synthetic));

        let bare_crate = base.join("bare-crate");
        fs::create_dir_all(&bare_crate).unwrap();
        fs::write(bare_crate.join("Cargo.toml"), "[package]\n").unwrap();
        assert!(!looks_like_tofu_root(&bare_crate));

        let legacy_python = base.join("legacy-python");
        fs::create_dir_all(&legacy_python).unwrap();
        fs::write(legacy_python.join("server.py"), "# retired\n").unwrap();
        fs::write(legacy_python.join("stop.sh"), "#!/bin/sh\n").unwrap();
        assert!(!looks_like_tofu_root(&legacy_python));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn invoked_as_manager_handles_windows_paths_and_case() {
        assert!(invoked_as_manager("tofu-manager"));
        assert!(invoked_as_manager("/usr/local/bin/tofu-manager"));
        assert!(invoked_as_manager(
            r"C:\Program Files\Tofu\bin\tofu-manager.exe"
        ));
        assert!(invoked_as_manager(r"C:\Tofu\TOFU-MANAGER.EXE"));
        assert!(!invoked_as_manager(r"C:\Tofu\tofu.exe"));
        assert!(!invoked_as_manager(r"C:\Tofu\Tofu.exe"));
    }
}
