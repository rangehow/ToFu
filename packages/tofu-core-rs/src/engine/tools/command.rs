//! Production `run_command` tool adapter preserving ALL standing invariants
//! (`docs/RUST_REWRITE_EVIDENCE.md` "Behaviours that are easy to lose"):
//! - Own session & process group (`setsid()` in `pre_exec`)
//! - `oom_score_adj=1000` (and nice 19) written in `pre_exec` on Linux while
//!   leaving the parent server process's OOM score and priority untouched
//! - Scrubbed child environment (`packages/tofu-core-rs/src/tools_catalog`) stripping
//!   ambient credentials and server-private storage handles
//! - Orthogonal reporting of `timed_out`, `cancelled`, `exit_code`, `signal`,
//!   and `error_kind` independently
//! - Process-group reaping (`SIGTERM` -> grace -> `SIGKILL` to `-pgid`) on
//!   cancellation or timeout, joining reader threads and direct child exit so
//!   zero orphaned grandchildren or zombies survive
//! - Live PID & foreground command handoff integration with `ActiveTurnRegistry`
//!   for `command_control_v1` `interrupt` and `background` RPCs.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::engine::cancel::CancelToken;
use crate::engine::resident::{ActiveTurnRegistry, BackgroundCommandHandle};
use crate::engine::types::ToolRun;

use super::fs_ops::resolve_confined_path;
use super::os_sandbox::{PreparedSandbox, SandboxPolicy};

const DEFAULT_GREP_IGNORE_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
    ".tofu_trash",
    "dist",
    "build",
];

fn global_grep_circuit() -> &'static Mutex<tofu_project::grep_circuit::GrepTimeoutCircuit> {
    static CIRCUIT: OnceLock<Mutex<tofu_project::grep_circuit::GrepTimeoutCircuit>> =
        OnceLock::new();
    CIRCUIT.get_or_init(|| Mutex::new(tofu_project::grep_circuit::GrepTimeoutCircuit::new()))
}

fn discovered_rg_binary() -> Option<&'static str> {
    static RG_BIN: OnceLock<Option<String>> = OnceLock::new();
    RG_BIN
        .get_or_init(|| {
            let path_var = std::env::var_os("PATH")?;
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("rg");
                if candidate.is_file() {
                    return candidate.to_str().map(str::to_owned);
                }
            }
            None
        })
        .as_deref()
}

fn epoch_seconds_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Evaluate all static shell safety analyzers (`dangerous_cmd`, `delete_guard`,
/// `git_guard`) before spawning a shell child. Returns `Some(refusal_message)`
/// when execution must be blocked fail-closed before entry.
#[cfg(test)]
pub(crate) fn evaluate_static_command_guards(
    command: &str,
    cwd: &Path,
    workspace_root: &Path,
) -> Option<String> {
    evaluate_static_command_guards_with_roots(command, cwd, workspace_root, &[])
}

/// Same as [`evaluate_static_command_guards`], additionally honoring explicit
/// `extra_writable_roots` (when `/` is granted in standalone container /
/// `--sandbox none` mode, non-shallow deletes like `rm -rf /tmp/maptest` are
/// permitted while catastrophic `shallow`, `home`, `workspace`, and `repository`
/// deletes remain strictly blocked).
pub(crate) fn evaluate_static_command_guards_with_roots(
    command: &str,
    cwd: &Path,
    workspace_root: &Path,
    extra_writable_roots: &[PathBuf],
) -> Option<String> {
    if let Some(rule) = tofu_project::dangerous_cmd::dangerous_command_rule(command) {
        return Some(format!(
            "[dangerous-command-guard] REFUSED before execution: blocked by rule `{rule}`."
        ));
    }

    let cwd_str = cwd.to_string_lossy();
    let ws_real = std::fs::canonicalize(workspace_root)
        .unwrap_or_else(|_| workspace_root.to_path_buf())
        .to_string_lossy()
        .into_owned();
    let home = std::env::var("HOME").unwrap_or_else(|_| "/".to_owned());
    let allow_outside_containment = extra_writable_roots.iter().any(|p| p == Path::new("/"));
    if let Some((target, reason, why)) = tofu_project::delete_guard::catastrophic_delete_detail(
        command,
        Some(cwd_str.as_ref()),
        None,
        &home,
        2,
        Some(ws_real),
    ) {
        if !(allow_outside_containment && reason == "containment") {
            return Some(tofu_project::delete_guard::delete_refusal_message(
                &target, &reason, &why,
            ));
        }
    }

    if tofu_project::git_guard::extract_ack(command).is_none() {
        let diag = tofu_project::git_guard::command_diagnostics(command, true);
        if diag.get("classification").and_then(Value::as_str) == Some("tree_destroying") {
            let refusal = tofu_project::git_guard::format_refusal(command, &[], None, true);
            return Some(format!("Error (git_guard): {refusal}"));
        }
    }

    if let Some(intent) =
        tofu_project::download_intent::parse_authenticated_download_command(command)
    {
        if !intent.block_reason.is_empty() {
            return Some(format!(
                "[download-guard] REFUSED cookie-authenticated {} download to `{}`: {}.",
                intent.downloader, intent.requested_output, intent.block_reason
            ));
        }
    }

    None
}

/// Fast-path execution for safe `ls` or `find` shell commands without forking `/bin/sh`.
fn try_readonly_shell_fast_path(
    command: &str,
    cwd: &Path,
    workspace_root: &Path,
) -> Option<ToolRun> {
    if let Some(ls_plan) = tofu_project::run_cmd_core::parse_safe_directory_listing_command(command)
    {
        let rel = ls_plan.get("path").and_then(Value::as_str).unwrap_or(".");
        let show_hidden = ls_plan
            .get("show_hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let target_base = if rel == "." || rel.is_empty() {
            cwd.to_path_buf()
        } else {
            resolve_confined_path(workspace_root, rel).ok()?
        };
        if !target_base.is_dir() {
            return None;
        }
        let entries_rd = std::fs::read_dir(&target_base).ok()?;
        let mut names: Vec<String> = Vec::new();
        for entry in entries_rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            names.push(name);
        }
        names.sort();
        let body = if names.is_empty() {
            String::new()
        } else {
            format!("{}\n", names.join("\n"))
        };
        return Some(ToolRun::Finished {
            output: body,
            is_error: false,
        });
    }

    if let Some(find_plan) = tofu_project::run_cmd_core::parse_safe_file_find_command(command) {
        let root_str = find_plan.get("root").and_then(Value::as_str).unwrap_or(".");
        if root_str.starts_with('/') {
            resolve_confined_path(workspace_root, root_str).ok()?;
        }
        let patterns: Vec<String> = find_plan
            .get("patterns")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let case_sensitive = find_plan
            .get("case_sensitive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let entry_type = find_plan
            .get("entry_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let max_depth = find_plan
            .get("max_depth")
            .and_then(Value::as_u64)
            .map(|v| v as usize);
        let min_depth = find_plan
            .get("min_depth")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let tail_ops = find_plan
            .get("tail_ops")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        // Only run fast path when there are no complex tail ops (or simple head/sort/wc).
        let mut head_limit: Option<usize> = None;
        let mut sort_lines = false;
        let mut count_only = false;
        for op in &tail_ops {
            match op.get("op").and_then(Value::as_str) {
                Some("head") => {
                    head_limit = op.get("n").and_then(Value::as_u64).map(|n| n as usize);
                }
                Some("sort") => sort_lines = true,
                Some("wc_l") => count_only = true,
                _ => return None,
            }
        }
        let result = tofu_project::shell_find_core::shell_find(
            &cwd.to_string_lossy(),
            root_str,
            &patterns,
            case_sensitive,
            entry_type,
            max_depth,
            min_depth,
            if sort_lines || count_only {
                None
            } else {
                head_limit
            },
            200_000,
            10,
        )?;
        if result.get("truncated").and_then(Value::as_bool) == Some(true)
            && (sort_lines || count_only)
        {
            return None;
        }
        let mut entries: Vec<String> = result
            .get("entries")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
        if sort_lines {
            entries.sort();
        }
        if let Some(limit) = head_limit {
            entries.truncate(limit);
        }
        let mut body = String::new();
        if count_only {
            body.push_str(&format!("{}\n", entries.len()));
        } else if !entries.is_empty() {
            body.push_str(&entries.join("\n"));
            body.push('\n');
        }
        return Some(ToolRun::Finished {
            output: body,
            is_error: false,
        });
    }

    None
}

/// Apply `grep` -> `rg` redirection (with `GrepTimeoutCircuit` protection) and
/// reversible `.tofu_trash` soft-delete wrapping for Git workspaces.
fn prepare_rewritten_shell_command(
    command: &str,
    cwd: &Path,
    workspace_root: &Path,
    owner_user_id: u64,
) -> Result<(String, Option<String>), String> {
    let cwd_str = cwd.to_string_lossy();
    let ignore_dirs: Vec<String> = DEFAULT_GREP_IGNORE_DIRS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let rg_bin = discovered_rg_binary();
    let mut grep_circuit_target: Option<String> = None;

    let mut effective = if let Some(plan) = tofu_project::grep_redirect::plan_grep_redirect(
        command,
        cwd_str.as_ref(),
        None,
        rg_bin.is_some(),
        rg_bin,
        "grep",
        &ignore_dirs,
    ) {
        if let Some(reason) = plan.refusal_reason {
            let seg = plan.refused_segment.unwrap_or_else(|| "grep".to_owned());
            return Err(format!(
                "[grep-guard] REFUSED filesystem grep segment `{seg}`: {reason}. Use `search_files` instead."
            ));
        }
        if plan.n_redirected > 0 {
            let target_key = cwd_str.as_ref().to_owned();
            let now = epoch_seconds_now();
            let owner_key = owner_user_id.to_string();
            if let Some(decision) = global_grep_circuit()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .check(Some(owner_key.as_str()), &target_key, None, now, 60.0, 256)
            {
                return Err(format!(
                    "[grep-circuit] Directory `{target_key}` recently timed out on filesystem grep ({:.0}s cooldown remaining). Use `search_files` with a narrower `path` or `include` glob.",
                    decision.remaining_seconds
                ));
            }
            grep_circuit_target = Some(target_key);
        }
        plan.rewritten.unwrap_or_else(|| command.to_owned())
    } else {
        tofu_project::run_cmd_core::maybe_harden_grep_command(command, &ignore_dirs)
    };

    // Transparent reversible soft-delete trash inside Git workspaces.
    let is_git_workspace = workspace_root != Path::new("/") && workspace_root.join(".git").exists();
    if is_git_workspace {
        effective = tofu_project::run_cmd_core::maybe_wrap_rm_with_trash(
            &effective,
            cwd_str.as_ref(),
            ".tofu_trash",
            7,
            true,
        );
    }

    // Harden recognized HTTP probes (`curl -q`) and curl/wget file transfers
    // (`env -u SSLKEYLOGFILE -u QLOGDIR -u CURL_MEMDEBUG ... -q/--no-config`).
    if let Some(hardened_probe) = tofu_project::network_probe::prepare_network_probe(&effective) {
        effective = hardened_probe;
    } else {
        effective = tofu_project::network_probe::prepare_file_transfers(&effective);
    }

    Ok((effective, grep_circuit_target))
}

const DEFAULT_TOOLCHAIN_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

pub(super) fn default_toolchain_tmp_roots(extra_env: &BTreeMap<String, String>) -> Vec<String> {
    let mut roots = vec![
        "/tmp".to_owned(),
        "/var/tmp".to_owned(),
        "/dev/shm".to_owned(),
    ];
    let proc_tmp = std::env::temp_dir().to_string_lossy().into_owned();
    if !proc_tmp.is_empty() && !roots.iter().any(|r| r == &proc_tmp) {
        roots.push(proc_tmp);
    }
    if let Some(cmd_tmp) = extra_env.get("TMPDIR").filter(|s| !s.is_empty()) {
        if !roots.iter().any(|r| r == cmd_tmp) {
            roots.push(cmd_tmp.clone());
        }
    }
    roots
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToolchainCacheKey {
    canonical_path: PathBuf,
    mtime: Option<SystemTime>,
    len: u64,
    tmp_roots: Vec<String>,
}

fn cached_toolchain_registry(
    project_root: &Path,
    tmp_roots: &[String],
) -> Result<Option<Arc<serde_json::Map<String, Value>>>, String> {
    static CACHE: OnceLock<
        Mutex<std::collections::HashMap<ToolchainCacheKey, Arc<serde_json::Map<String, Value>>>>,
    > = OnceLock::new();

    let root_str = project_root.to_string_lossy();
    if root_str.is_empty() {
        return Ok(None);
    }
    let registry_path = project_root.join(tofu_project::toolchains_core::REGISTRY_FILENAME);
    let meta = match std::fs::metadata(&registry_path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(format!(
                "Error starting command: {}: cannot be read ({err})",
                registry_path.display()
            ));
        }
    };
    let canonical_path =
        std::fs::canonicalize(&registry_path).unwrap_or_else(|_| registry_path.clone());
    let key = ToolchainCacheKey {
        canonical_path,
        mtime: meta.modified().ok(),
        len: meta.len(),
        tmp_roots: tmp_roots.to_vec(),
    };
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .cloned()
    {
        return Ok(Some(hit));
    }
    let parsed = tofu_project::toolchains_core::load_registry(Some(root_str.as_ref()), tmp_roots)
        .map_err(|err| format!("Error starting command: {err}"))?;
    let Some(Value::Object(map)) = parsed else {
        return Ok(None);
    };
    let entry = Arc::new(map);
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|existing, _| {
        !(existing.canonical_path == key.canonical_path && existing.tmp_roots == key.tmp_roots)
    });
    guard.insert(key, Arc::clone(&entry));
    Ok(Some(entry))
}

/// Load and apply `tofu.toolchains.json` from `project_root` into `extra_env`,
/// caching the validated registry in-process keyed by exact
/// `(canonical_path, mtime, len, tmp_roots)` witness while checking each
/// toolchain location directory dynamically per invocation.
pub(crate) fn apply_project_toolchains_with_tmp_roots(
    project_root: &Path,
    extra_env: &mut BTreeMap<String, String>,
    tmp_roots: &[String],
) -> Result<Option<String>, String> {
    let Some(reg) = cached_toolchain_registry(project_root, tmp_roots)? else {
        return Ok(None);
    };
    if reg.is_empty() {
        return Ok(None);
    }
    let inherited_path = extra_env
        .get("PATH")
        .cloned()
        .or_else(|| std::env::var("PATH").ok());
    let mut prepend: Vec<String> = Vec::new();
    let mut append: Vec<String> = Vec::new();
    let mut applied: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for (name, spec_val) in reg.iter() {
        let loc = spec_val["location"].as_str().unwrap_or("");
        if !Path::new(loc).is_dir() {
            missing.push(name.clone());
            continue;
        }
        applied.push(name.clone());
        if let Some(arr) = spec_val["path"].as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    prepend.push(tofu_project::shlex_compat::posix_join(loc, s));
                }
            }
        }
        if let Some(arr) = spec_val["path_append"].as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    append.push(tofu_project::shlex_compat::posix_join(loc, s));
                }
            }
        }
        if let Some(env_obj) = spec_val["env"].as_object() {
            for (k, v) in env_obj {
                if let Some(s) = v.as_str() {
                    extra_env.insert(k.clone(), s.to_owned());
                }
            }
        }
    }
    let existing = inherited_path.as_deref().unwrap_or(DEFAULT_TOOLCHAIN_PATH);
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut combined: Vec<String> = Vec::new();
    for item in prepend
        .into_iter()
        .chain(existing.split(':').map(str::to_owned))
        .chain(append)
    {
        if seen.insert(item.clone()) {
            combined.push(item);
        }
    }
    extra_env.insert("PATH".to_owned(), combined.join(":"));
    extra_env.insert("TOFU_TOOLCHAINS".to_owned(), applied.join(","));
    let missing_names = if missing.is_empty() {
        extra_env.remove("TOFU_TOOLCHAINS_MISSING");
        None
    } else {
        let joined = missing.join(",");
        extra_env.insert("TOFU_TOOLCHAINS_MISSING".to_owned(), joined.clone());
        Some(joined)
    };
    Ok(missing_names)
}

/// Apply Python bytecode cache isolation (`PYTHONPYCACHEPREFIX`) via
/// `tofu_project::pycache_policy` so Python workloads do not litter project
/// workspaces with `__pycache__` trees. Returns the created cache directory
/// when one should be added to writable sandbox roots.
fn apply_pycache_policy(
    command: &str,
    workspace_root: &Path,
    owner_user_id: u64,
    extra_env: &mut BTreeMap<String, String>,
    data_root: Option<&Path>,
) -> Option<PathBuf> {
    let argv = tofu_project::pycache_policy::parse_python_workload(command)?;
    if extra_env.contains_key("PYTHONPYCACHEPREFIX")
        || extra_env.contains_key("PYTHONDONTWRITEBYTECODE")
        || std::env::var_os("PYTHONPYCACHEPREFIX").is_some()
        || std::env::var_os("PYTHONDONTWRITEBYTECODE").is_some()
    {
        return None;
    }
    let raw_mode = extra_env
        .get("TOFU_PYCACHE_MODE")
        .cloned()
        .or_else(|| std::env::var("TOFU_PYCACHE_MODE").ok())
        .unwrap_or_else(|| "auto".to_owned());
    let mode = tofu_project::pycache_policy::parse_cache_mode(&raw_mode);
    if mode == "off" {
        return None;
    }
    let _auto_seed = tofu_project::pycache_policy::auto_seed_workload(&argv);
    let cache_base = extra_env
        .get("TMPDIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| data_root.map(|root| root.join("cache")))?;

    #[cfg(unix)]
    let (ws_dev, ws_ino) = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(workspace_root)
            .map(|m| (m.dev(), m.ino()))
            .unwrap_or((0, 0))
    };
    #[cfg(not(unix))]
    let (ws_dev, ws_ino) = (0u64, 0u64);

    let interpreter = argv.first().map(String::as_str).unwrap_or("python3");
    let virtual_env = extra_env
        .get("VIRTUAL_ENV")
        .cloned()
        .or_else(|| std::env::var("VIRTUAL_ENV").ok())
        .unwrap_or_default();
    let ns = tofu_project::pycache_policy::namespace_name_from_stats(
        owner_user_id as i64,
        &workspace_root.to_string_lossy(),
        ws_dev,
        ws_ino,
        interpreter,
        0,
        0,
        0,
        0,
        &virtual_env,
    );
    let pycache_dir = cache_base.join("tofu-pycache").join(ns);
    if std::fs::create_dir_all(&pycache_dir).is_err() {
        return None;
    }
    extra_env.insert(
        "PYTHONPYCACHEPREFIX".to_owned(),
        pycache_dir.to_string_lossy().into_owned(),
    );
    Some(pycache_dir)
}

/// Classify a shell command as a config-proven `uv` / `pip` package registry
/// install using `tofu_project::package_network` against the effective child
/// environment.
pub(crate) fn classify_package_registry_command(
    command: &str,
    extra_env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Option<tofu_project::package_network::PackageRegistryResult> {
    let mut child_env: std::collections::HashMap<String, String> =
        scrubbed_child_environment().into_iter().collect();
    for (k, v) in extra_env {
        child_env.insert(k.clone(), v.clone());
    }
    classify_package_registry_command_with_env(command, &child_env, cwd)
}

pub(crate) fn classify_package_registry_command_with_env(
    command: &str,
    child_env: &std::collections::HashMap<String, String>,
    cwd: &Path,
) -> Option<tofu_project::package_network::PackageRegistryResult> {
    if !command.contains("pip") && !command.contains("uv") {
        return None;
    }
    let raw_groups = tofu_project::command_setup::scan(command, false).ok()?;
    let assign_re = tofu_project::shell_lex::env_assignment_guard_re();
    let mut groups: Vec<(Vec<String>, std::collections::HashMap<String, String>)> =
        Vec::with_capacity(raw_groups.len());
    for (seg, _) in raw_groups {
        let trimmed = seg.trim();
        if trimmed.is_empty() {
            continue;
        }
        let tokens = tofu_project::shlex_compat::shlex_split(trimmed).ok()?;
        let mut assignments = std::collections::HashMap::new();
        let mut idx = 0usize;
        while idx < tokens.len() && assign_re.is_match(&tokens[idx]) {
            if let Some((k, v)) = tokens[idx].split_once('=') {
                assignments.insert(k.to_owned(), v.to_owned());
            }
            idx += 1;
        }
        groups.push((tokens[idx..].to_vec(), assignments));
    }
    if groups.is_empty() {
        return None;
    }
    let res = tofu_project::package_network::prepare_package_registry(
        command,
        &groups,
        child_env,
        cwd.to_str(),
        std::env::consts::OS,
        false,
    );
    res.handled.then_some(res)
}

fn has_carriage_return_overwrite(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'\r' && bytes.get(idx + 1) != Some(&b'\n') {
            return true;
        }
    }
    false
}

/// Normalize terminal ANSI escapes / carriage-return overwrites / backspaces
/// with `tofu_project::ansi_normalize::AnsiState` only when control bytes are
/// present (preserving raw structured outputs such as JSON and TSV verbatim),
/// then apply structural log/progress folding via `output_clean`.
pub(super) fn normalize_command_stream(raw: &str) -> String {
    let normalized =
        if raw.contains('\x1b') || raw.contains('\x08') || has_carriage_return_overwrite(raw) {
            let trailing_newline = raw.ends_with('\n');
            let mut state = tofu_project::ansi_normalize::AnsiState::new();
            let (mut out, _) = state.feed(raw);
            let tail = state.flush();
            if !tail.is_empty() {
                if !trailing_newline && tail.ends_with('\n') {
                    out.push_str(&tail[..tail.len() - 1]);
                } else {
                    out.push_str(&tail);
                }
            }
            out
        } else {
            raw.to_owned()
        };
    tofu_project::output_clean::clean_command_output(&normalized)
}

/// Bounded capture per stream (stdout/stderr) while continuing to drain pipes
/// so noisy commands cannot deadlock or OOM the execution host.
pub(super) const MAX_CAPTURE_BYTES: usize = 512 * 1024;
/// Grace window between `SIGTERM` and `SIGKILL` when reaping a process group.
pub(in crate::engine) const REAP_GRACE_MS: u64 = 200;
/// Cadence for observing exit while handling interactive command control.
pub(in crate::engine) const COMMAND_POLL_MS: u64 = 10;
/// Fixed elapsed-process threshold in docs/modules/task_engine.md.
const AUTO_BACKGROUND_AFTER: Duration = Duration::from_secs(120);

fn automatic_handoff_due(spawned_at: Option<Instant>, now: Instant) -> bool {
    spawned_at.is_some_and(|spawned_at| {
        now.saturating_duration_since(spawned_at) >= AUTO_BACKGROUND_AFTER
    })
}

/// Exact sensitive variable names withheld from child processes
/// (`packages/tofu-core-rs/src/tools_catalog`).
const SENSITIVE_ENV_EXACT: [&str; 7] = [
    "AWS_ACCESS_KEY_ID",
    "DATABASE_URL",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "MYSQL_PWD",
    "PGPASSWORD",
    "REDIS_URL",
    "SSH_AUTH_SOCK",
];

/// Server-private storage handles withheld from every child Tofu starts
/// (`packages/tofu-core-rs/src/tools_catalog`).
const SERVER_PRIVATE_STORAGE_ENV: [&str; 6] = [
    "TOFU_STORAGE_CONNECTION_FILE",
    "TOFU_STORAGE_PARENT_PID",
    "TOFU_STORAGE_RETAINED_ENGINE_SHA256",
    "TOFU_STORAGE_SERVICE_ID",
    "TOFU_STORAGE_SERVICE_STATE",
    "TOFU_STORAGE_TOKEN",
];

/// Sensitive variable suffixes (`packages/tofu-core-rs/src/tools_catalog`).
const SENSITIVE_ENV_SUFFIXES: [&str; 13] = [
    "API_KEY",
    "API_KEYS",
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWORDS",
    "PASSWD",
    "PASSWDS",
    "PRIVATE_KEY",
    "ACCESS_KEY",
    "AUTH",
];

/// Returns true if `name` must be withheld from child process environments.
pub fn is_sensitive_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    if SENSITIVE_ENV_EXACT.contains(&upper.as_str())
        || SERVER_PRIVATE_STORAGE_ENV.contains(&upper.as_str())
    {
        return true;
    }
    for suffix in SENSITIVE_ENV_SUFFIXES {
        if upper == suffix {
            return true;
        }
        if let Some(prefix) = upper.strip_suffix(suffix) {
            if prefix.ends_with('_') {
                return true;
            }
        }
    }
    false
}

/// Build the scrubbed child environment from the current process environment,
/// matching `packages/tofu-core-rs/src/tools_catalog`.
pub fn scrubbed_child_environment() -> BTreeMap<String, String> {
    let mut env = scrub_environment(std::env::vars());
    for (k, v) in tofu_project::git_lanes_engine::shared_build_cache_env() {
        env.entry(k).or_insert(v);
    }
    env
}

/// Pure helper for scrubbing an arbitrary key/value environment iterator.
pub fn scrub_environment<I>(vars: I) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (String, String)>,
{
    vars.into_iter()
        .filter(|(k, _)| !is_sensitive_env_name(k))
        .collect()
}

/// Independently reported orthogonal outcomes of one `run_command` invocation
/// (`docs/DEFENSIVE_PATTERNS.md` "Report orthogonal outcomes independently").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub interrupted: bool,
    pub backgrounded: bool,
    pub background_command_id: Option<String>,
    pub error_kind: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub pid: Option<u32>,
}

impl CommandOutcome {
    pub fn is_error(&self) -> bool {
        if self.backgrounded {
            return false;
        }
        self.timed_out
            || self.cancelled
            || self.interrupted
            || self.error_kind.is_some()
            || self.exit_code != Some(0)
    }

    pub fn format_tool_output(&self, _command: &str) -> String {
        if self.backgrounded {
            let bg_id = self.background_command_id.as_deref().unwrap_or("");
            let pid = self.pid.unwrap_or(0);
            return format!("[backgrounded: command_id={bg_id} pid={pid}]");
        }
        let clean_stdout = normalize_command_stream(&self.stdout);
        let clean_stderr = normalize_command_stream(&self.stderr);
        let mut out = String::with_capacity(clean_stdout.len() + clean_stderr.len() + 48);
        out.push_str(&clean_stdout);
        if !clean_stdout.is_empty() && !clean_stderr.is_empty() && !clean_stdout.ends_with('\n') {
            out.push('\n');
        }
        out.push_str(&clean_stderr);

        let is_clean_zero = self.exit_code == Some(0)
            && !self.timed_out
            && !self.cancelled
            && !self.interrupted
            && self.signal.is_none()
            && self.error_kind.is_none();
        if is_clean_zero {
            return out;
        }

        let mut status_lines: Vec<String> = Vec::new();
        if self.timed_out {
            status_lines.push("[Command timed out]".to_owned());
        }
        if self.interrupted && !self.cancelled {
            status_lines.push("[Command interrupted by user]".to_owned());
        } else if self.cancelled {
            status_lines.push("[Command cancelled]".to_owned());
        }
        if let Some(sig) = self.signal {
            status_lines.push(format!("[Terminated by signal {sig}]"));
        }
        match self.exit_code {
            None if self.cancelled || self.interrupted => {
                status_lines.push("[exit status unavailable]".to_owned())
            }
            Some(0) => {}
            Some(code) => status_lines.push(format!("[exit code: {code}]")),
            None if !self.timed_out && self.signal.is_none() => {
                status_lines.push("[exit code: -1]".to_owned());
            }
            None => {}
        }
        if !status_lines.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str(&status_lines.join("\n"));
        }
        out
    }
}

#[derive(Default)]
struct HandoffState {
    requested_until: Option<Instant>,
    completed: Option<(Instant, String)>,
    closed: bool,
}

impl HandoffState {
    fn is_pending_at(&self, now: Instant) -> bool {
        !self.closed && self.requested_until.is_some_and(|deadline| now < deadline)
    }
}

#[derive(Default)]
struct WakeState {
    exited: Option<std::io::Result<std::process::ExitStatus>>,
    pipes_closed: u8,
    pipes_closed_mask: u8,
    seq: u64,
}

fn pipe_stream_bit(stream_label: &str) -> u8 {
    match stream_label {
        "stdout" => 1 << 0,
        "stderr" => 1 << 1,
        _ => 0,
    }
}

/// Zero-unsafe event-driven wakeup hub shared by child exit waiter, pipe EOF
/// drainers, cancel/interrupt tokens, background handoff requests, and stdin
/// responses so foreground commands wait with 0 ms polling floor.
#[derive(Default)]
struct ForegroundWake {
    state: Mutex<WakeState>,
    cv: Condvar,
}

impl ForegroundWake {
    fn notify(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.seq = guard.seq.wrapping_add(1);
        self.cv.notify_all();
    }

    fn notify_pipe_closed(&self, stream_label: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.pipes_closed = guard.pipes_closed.saturating_add(1);
        guard.pipes_closed_mask |= pipe_stream_bit(stream_label);
        guard.seq = guard.seq.wrapping_add(1);
        self.cv.notify_all();
    }

    fn is_pipe_closed(&self, stream_label: &str) -> bool {
        let bit = pipe_stream_bit(stream_label);
        if bit == 0 {
            return false;
        }
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.pipes_closed_mask & bit) != 0
    }

    fn record_exit(&self, result: std::io::Result<std::process::ExitStatus>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.exited = Some(result);
        guard.seq = guard.seq.wrapping_add(1);
        self.cv.notify_all();
    }

    fn snapshot_seq(&self) -> (u64, u8) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.seq, guard.pipes_closed)
    }

    fn wait_change(&self, seen_seq: u64, max_wait: Option<Duration>) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.seq != seen_seq {
            return;
        }
        match max_wait {
            Some(dur) if dur.is_zero() => {}
            Some(dur) => {
                let _ = self
                    .cv
                    .wait_timeout(guard, dur)
                    .unwrap_or_else(|e| e.into_inner());
            }
            None => {
                drop(self.cv.wait(guard).unwrap_or_else(|e| e.into_inner()));
            }
        }
    }

    fn take_exit(&self) -> Option<std::io::Result<std::process::ExitStatus>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.exited.take()
    }

    #[cfg(unix)]
    fn wait_for_exit_for(
        &self,
        max_wait: Duration,
    ) -> Option<std::io::Result<std::process::ExitStatus>> {
        let deadline = Instant::now() + max_wait;
        loop {
            let (seen_seq, _) = self.snapshot_seq();
            if let Some(res) = self.take_exit() {
                return Some(res);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            self.wait_change(seen_seq, Some(remaining));
        }
    }

    fn wait_for_pipes_closed(&self, expected: u8, max_wait: Duration) -> bool {
        let deadline = Instant::now() + max_wait;
        loop {
            let (seen_seq, pipes_closed) = self.snapshot_seq();
            if pipes_closed >= expected {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            self.wait_change(seen_seq, Some(remaining));
        }
    }

    fn wait_for_pipes_closed_or_cancel(
        &self,
        expected: u8,
        bounded_after_cancel: bool,
        cancel: &CancelToken,
        grace: Duration,
    ) -> bool {
        if bounded_after_cancel || cancel.is_cancelled() {
            return self.wait_for_pipes_closed(expected, grace);
        }
        loop {
            let (seen_seq, pipes_closed) = self.snapshot_seq();
            if pipes_closed >= expected {
                return true;
            }
            if cancel.is_cancelled() {
                return self.wait_for_pipes_closed(expected, grace);
            }
            self.wait_change(seen_seq, None);
        }
    }
}

/// Join stdout/stderr pipe drainers. On normal exit, waits to EOF so output is
/// never truncated while continuing to observe `cancel`. When cancelled before
/// or during the wait (once `reap_now()` has run), bounds the wait on `wake` by
/// `REAP_GRACE_MS` and detaches any reader still blocked because a detached
/// descendant (e.g. `setsid()`) kept the pipe open.
fn collect_pipe_outputs(
    stdout_handle: Option<JoinHandle<String>>,
    stderr_handle: Option<JoinHandle<String>>,
    wake: &Arc<ForegroundWake>,
    pipes_expected: u8,
    bounded_after_cancel: bool,
    cancel: &CancelToken,
    pid: u32,
) -> (String, String) {
    let all_closed = if pipes_expected > 0 {
        let _cancel_wake = (!bounded_after_cancel && !cancel.is_cancelled()).then(|| {
            let wake_on_cancel = Arc::clone(wake);
            cancel.on_cancel(move || wake_on_cancel.notify())
        });
        wake.wait_for_pipes_closed_or_cancel(
            pipes_expected,
            bounded_after_cancel,
            cancel,
            Duration::from_millis(REAP_GRACE_MS),
        )
    } else {
        true
    };
    let join_or_detach = |handle: Option<JoinHandle<String>>, stream: &str| {
        let Some(handle) = handle else {
            return String::new();
        };
        if all_closed || wake.is_pipe_closed(stream) || handle.is_finished() {
            handle.join().unwrap_or_default()
        } else {
            eprintln!(
                "tofu-core-rs command: detached {stream} drainer for cancelled pid={pid} after {REAP_GRACE_MS}ms (a detached descendant kept the pipe open)"
            );
            drop(handle);
            String::new()
        }
    };
    (
        join_or_detach(stdout_handle, "stdout"),
        join_or_detach(stderr_handle, "stderr"),
    )
}

#[derive(Default)]
struct CommandHandoff {
    state: Mutex<HandoffState>,
    changed: Condvar,
    wake: Option<Arc<ForegroundWake>>,
}

impl CommandHandoff {
    fn with_wake(wake: Arc<ForegroundWake>) -> Self {
        Self {
            state: Mutex::new(HandoffState::default()),
            changed: Condvar::new(),
            wake: Some(wake),
        }
    }

    fn request(&self, deadline: Instant) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || Instant::now() >= deadline {
            return None;
        }
        state.requested_until = Some(
            state
                .requested_until
                .map_or(deadline, |old| old.max(deadline)),
        );
        if let Some(wake) = &self.wake {
            wake.notify();
        }
        loop {
            if state.completed.is_some() || state.closed || Instant::now() >= deadline {
                return state
                    .completed
                    .as_ref()
                    .filter(|(at, _)| *at <= deadline)
                    .map(|(_, id)| id.clone());
            }
            (state, _) = self
                .changed
                .wait_timeout(state, deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        self.changed.notify_all();
    }
}

const FOREGROUND_COMMAND_DIR: &str = "foreground_commands";

/// RAII guard for a persisted foreground child command record under
/// `<data_root>/foreground_commands/`. Removing on normal exit or background
/// handoff guarantees only truly orphaned process groups from a crashed parent
/// remain on disk for the next boot's [`sweep_orphaned_foreground_commands`].
struct ForegroundCommandRecordGuard {
    path: PathBuf,
}

impl ForegroundCommandRecordGuard {
    fn acquire(data_root: &Path, spec: &CommandSpec, pid: u32) -> Option<Self> {
        let dir = data_root.join(FOREGROUND_COMMAND_DIR);
        std::fs::create_dir_all(&dir).ok()?;
        let owner_pid = std::process::id();
        let owner_identity = tofu_process_identity::checkpoint_writer::capture();
        let child_identity = tofu_process_identity::checkpoint_writer::capture_pid(pid);
        let started_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let sanitized_call: String = spec
            .tool_call_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(40)
            .collect();
        let filename = format!("{owner_pid}_{pid}_{sanitized_call}.json");
        let path = dir.join(&filename);
        let tmp = dir.join(format!(".{filename}.tmp"));
        let cmd_preview: String = spec.command.chars().take(240).collect();
        let payload = json!({
            "version": 1,
            "pid": pid,
            "pgid": pid,
            "ownerPid": owner_pid,
            "ownerIdentity": owner_identity,
            "childIdentity": child_identity,
            "taskId": spec.task_id,
            "toolCallId": spec.tool_call_id,
            "command": cmd_preview,
            "startedAtMs": started_at_ms,
        });
        let bytes = serde_json::to_vec(&payload).ok()?;
        std::fs::write(&tmp, bytes).ok()?;
        if std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return None;
        }
        Some(Self { path })
    }
}

impl Drop for ForegroundCommandRecordGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// Reap orphaned foreground command process groups left behind by a crashed
/// `tofu-engine` or `tofu-server` process. Verifies BOTH that the original
/// owning server is dead AND that the child PID still matches its captured
/// kernel process identity (`boot_id` + `start_ticks` + isolated `pgid == pid`)
/// before sending `SIGTERM` -> grace -> `SIGKILL`, preventing any PID-reuse
/// or cross-instance accidents.
pub fn sweep_orphaned_foreground_commands(data_root: &Path) -> usize {
    let dir = data_root.join(FOREGROUND_COMMAND_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let my_pid = std::process::id();
    let mut reaped = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(&raw) else {
            let _ = std::fs::remove_file(&path);
            continue;
        };
        let owner_pid = record
            .get("ownerPid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok());
        if owner_pid == Some(my_pid) {
            continue;
        }
        // Never touch a record whose owning parent process is still alive.
        if let Some(owner_id) = record.get("ownerIdentity").filter(|v| v.is_object()) {
            match tofu_process_identity::checkpoint_writer::quiescent(owner_id) {
                Ok(false) => continue,
                Err(_) => continue,
                Ok(true) => {}
            }
        }
        let pid = record
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|v| *v > 1);
        let child_id = record.get("childIdentity").filter(|v| v.is_object());
        #[cfg(unix)]
        if let (Some(pid), Some(expected_child)) = (pid, child_id) {
            if tofu_process_identity::checkpoint_writer::capture_pid(pid).as_ref()
                == Some(expected_child)
            {
                let pgid = pid as libc::pid_t;
                // SAFETY: `getpgid` and `kill` are standard POSIX syscalls; we
                // verified `expected_child` matches the live process identity
                // and `getpgid(pid) == pid` (isolated setsid session leader).
                let actual_pgid = unsafe { libc::getpgid(pgid) };
                if actual_pgid == pgid {
                    unsafe { libc::kill(-pgid, libc::SIGTERM) };
                    let deadline = Instant::now() + Duration::from_millis(150);
                    while Instant::now() < deadline {
                        if unsafe { libc::kill(-pgid, 0) } != 0 {
                            break;
                        }
                        thread::sleep(Duration::from_millis(15));
                    }
                    unsafe { libc::kill(-pgid, libc::SIGKILL) };
                    reaped += 1;
                }
            }
        }
        #[cfg(not(unix))]
        let _ = (pid, child_id);
        let _ = std::fs::remove_file(&path);
    }
    reaped
}

/// Release the persisted foreground-command record for `session_id` because the
/// stop deliberately preserves that command session as the restart requester
/// (`ship` running inside a server-managed session). Without this, the
/// successor engine's startup orphan sweep would see a dead owner and SIGTERM
/// the requester's process group before it can finish its post-restart work.
pub fn release_preserved_foreground_command(data_root: &Path, session_id: u32) -> usize {
    let dir = data_root.join(FOREGROUND_COMMAND_DIR);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let mut released = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let matches = ["pid", "pgid"].iter().any(|key| {
            record
                .get(*key)
                .and_then(Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                == Some(session_id)
        });
        if matches && std::fs::remove_file(&path).is_ok() {
            released += 1;
        }
    }
    released
}

/// Parameters for executing one command.
pub struct CommandSpec {
    pub command: String,
    pub cwd: PathBuf,
    pub timeout: Option<Duration>,
    pub extra_env: BTreeMap<String, String>,
    pub owner_user_id: u64,
    pub task_id: String,
    pub tool_call_id: String,
    pub registry: Option<Arc<ActiveTurnRegistry>>,
}

#[cfg(target_os = "linux")]
pub(super) struct CommandInputEvents<'a> {
    pub(super) registry: &'a Arc<super::command_stdin::CommandStdinRegistry>,
    pub(super) owner: u64,
    pub(super) operation_id: &'a str,
    pub(super) take_prompt: &'a dyn Fn() -> Option<String>,
    pub(super) publish: &'a dyn Fn(&'static str, Value) -> Option<std::sync::mpsc::Receiver<bool>>,
}

#[cfg(target_os = "linux")]
mod prompt {
    use super::*;
    use rustix::event::{poll, PollFd, PollFlags};
    use std::fs::File;
    use std::os::fd::OwnedFd;

    #[derive(Default)]
    pub(super) struct Preview {
        pipe: std::sync::Weak<File>,
        latest: String,
        remaining: Option<u64>,
        captured: Option<String>,
    }
    type Slot = Option<Arc<Mutex<Preview>>>;

    enum Reader<R> {
        Direct(R),
        Watched {
            pipe: Arc<File>,
            preview: Arc<Mutex<Preview>>,
            wake: Arc<ForegroundWake>,
        },
    }

    pub(super) fn prompt_pipe<R: Read + Into<OwnedFd>>(
        reader: R,
        slot: &mut Slot,
        wake: &Arc<ForegroundWake>,
        interactive: bool,
    ) -> impl Read {
        if !interactive {
            return Reader::Direct(reader);
        }
        let pipe = Arc::new(File::from(reader.into()));
        let preview = Arc::new(Mutex::new(Preview {
            pipe: Arc::downgrade(&pipe),
            ..Preview::default()
        }));
        *slot = Some(preview.clone());
        Reader::Watched {
            pipe,
            preview,
            wake: wake.clone(),
        }
    }

    impl<R: Read> Read for Reader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let (pipe, preview, wake) = match self {
                Self::Direct(reader) => return reader.read(buf),
                Self::Watched {
                    pipe,
                    preview,
                    wake,
                } => (pipe, preview, wake),
            };
            // The drainer is the only consumer. Wait outside the lock, then
            // make removal from the pipe and preview publication indivisible.
            poll(&mut [PollFd::new(pipe.as_ref(), PollFlags::IN)], None)?;
            let mut state = preview.lock().unwrap_or_else(|e| e.into_inner());
            let count = pipe.as_ref().read(buf)?;
            if count != 0 {
                state.latest = String::from_utf8_lossy(&buf[..count]).into_owned();
                if let Some(left) = state.remaining {
                    if left > count as u64 {
                        state.remaining = Some(left - count as u64);
                    } else {
                        state.remaining = None;
                        state.captured =
                            Some(String::from_utf8_lossy(&buf[..left as usize]).into_owned());
                        drop(state);
                        wake.notify();
                    }
                }
            }
            Ok(count)
        }
    }

    impl<R> Drop for Reader<R> {
        fn drop(&mut self) {
            if let Self::Watched { preview, wake, .. } = self {
                let mut state = preview.lock().unwrap_or_else(|e| e.into_inner());
                state.pipe = Default::default();
                if state.remaining.take().is_some() {
                    drop(state);
                    wake.notify();
                }
            }
        }
    }

    pub(super) fn take_prompt(previews: &[Slot; 2]) -> Option<String> {
        let mut streams: Vec<_> = previews
            .iter()
            .flatten()
            .map(|p| p.lock().unwrap_or_else(|e| e.into_inner()))
            .collect();
        // Freeze both byte counts once, even when only one stream is ready.
        // Later writes cannot postpone the request or replace its prompt.
        for state in &mut streams {
            if state.remaining.is_none() && state.captured.is_none() {
                let queued = state
                    .pipe
                    .upgrade()
                    .and_then(|pipe| rustix::io::ioctl_fionread(pipe.as_ref()).ok())
                    .unwrap_or(0);
                if queued == 0 {
                    state.captured = Some(state.latest.clone());
                } else {
                    state.remaining = Some(queued);
                }
            }
        }
        if streams.iter().any(|state| state.remaining.is_some()) {
            return None;
        }
        let mut preview = String::new();
        for state in &mut streams {
            preview.push_str(&state.captured.take()?);
        }
        drop(streams);
        let mut lines: Vec<_> = preview.trim_end().lines().rev().take(5).collect();
        lines.reverse();
        Some(lines.join("\n"))
    }
}
#[cfg(target_os = "linux")]
use prompt::{prompt_pipe, take_prompt};

/// Drain a child stdout/stderr pipe to EOF using a tail-preserving ring buffer
/// bounded at `max_capture_bytes`. When output exceeds `max_capture_bytes`,
/// the complete stream is lazily spilled to `spill_path` (when supplied) so
/// compilation errors and test failure summaries at the tail are NEVER lost,
/// and the model can inspect earlier sections with `read_file`.
fn spawn_pipe_drainer_with_spill<R: Read + Send + 'static>(
    mut reader: R,
    on_eof: Option<Arc<ForegroundWake>>,
    max_capture_bytes: usize,
    spill_path: Option<PathBuf>,
    stream_label: &'static str,
) -> JoinHandle<String> {
    thread::spawn(move || {
        use std::collections::VecDeque;
        use std::io::Write;

        let cap = max_capture_bytes.max(1);
        let mut ring: VecDeque<u8> = VecDeque::new();
        let mut total_bytes: usize = 0;
        let mut truncated = false;
        let mut spill_writer: Option<std::io::BufWriter<std::fs::File>> = None;
        let mut spilled_to: Option<PathBuf> = None;
        let mut buf = [0u8; 4096];

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let chunk = &buf[..n];
                    total_bytes = total_bytes.saturating_add(n);
                    if !truncated && total_bytes > cap {
                        truncated = true;
                        if let Some(path) = spill_path.as_ref() {
                            if let Some(parent) = path.parent() {
                                let _ = std::fs::create_dir_all(parent);
                            }
                            if let Ok(file) = std::fs::File::create(path) {
                                let mut writer = std::io::BufWriter::new(file);
                                let (a, b) = ring.as_slices();
                                let ok = writer.write_all(a).is_ok()
                                    && writer.write_all(b).is_ok()
                                    && writer.write_all(chunk).is_ok();
                                if ok {
                                    spill_writer = Some(writer);
                                    spilled_to = Some(path.clone());
                                }
                            }
                        }
                    } else if let Some(writer) = spill_writer.as_mut() {
                        let _ = writer.write_all(chunk);
                    }

                    // Tail-preserving ring update: retain the last `cap` bytes.
                    if n >= cap {
                        ring.clear();
                        ring.extend(&chunk[n - cap..]);
                    } else {
                        let overflow = ring.len().saturating_add(n).saturating_sub(cap);
                        if overflow > 0 {
                            ring.drain(..overflow);
                        }
                        ring.extend(chunk);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if let Some(mut writer) = spill_writer {
            let _ = writer.flush();
        }
        if let Some(wake) = on_eof {
            wake.notify_pipe_closed(stream_label);
        }

        // Advance past any split leading UTF-8 continuation bytes after tail trim.
        if truncated {
            while let Some(&b) = ring.front() {
                if (b & 0b1100_0000) == 0b1000_0000 {
                    ring.pop_front();
                } else {
                    break;
                }
            }
        }
        let tail_bytes: Vec<u8> = ring.into_iter().collect();
        let tail_text = String::from_utf8_lossy(&tail_bytes).into_owned();
        if !truncated {
            return tail_text;
        }
        let omitted = total_bytes.saturating_sub(tail_bytes.len());
        if let Some(path) = spilled_to {
            format!(
                "[... {omitted} bytes truncated ({total_bytes} bytes total); full {stream_label} saved to {} (use read_file with start_line/end_line) — showing tail ...]\n{tail_text}",
                path.display()
            )
        } else {
            format!(
                "[... {omitted} bytes truncated ({total_bytes} bytes total) — showing tail ...]\n{tail_text}"
            )
        }
    })
}

/// Write `oom_score_adj=1000` and nice=19 using strictly async-signal-safe
/// syscalls inside `pre_exec` (never touches parent OOM score or stderr).
#[cfg(unix)]
pub(crate) fn apply_child_work_process_isolation() -> std::io::Result<()> {
    // 1. New session & process group: child PID becomes its PGID and SID.
    // SAFETY: `setsid` is async-signal-safe in post-fork child.
    unsafe {
        libc::setsid();
    }

    // 2. Linux OOM victim priority: `oom_score_adj=1000` so the kernel kills
    //    Tofu-started work before any server process.
    #[cfg(target_os = "linux")]
    unsafe {
        const PATH: &[u8] = b"/proc/self/oom_score_adj\0";
        const VALUE: &[u8] = b"1000\n";
        let fd = libc::open(PATH.as_ptr().cast(), libc::O_WRONLY);
        if fd >= 0 {
            let _ = libc::write(fd, VALUE.as_ptr().cast(), VALUE.len());
            let _ = libc::close(fd);
        }
    }

    // 3. Yield CPU to servers: best-effort nice 19 (unprivileged increase).
    // SAFETY: `setpriority` is async-signal-safe.
    unsafe {
        libc::setpriority(libc::PRIO_PROCESS, 0, 19);
    }

    Ok(())
}

/// Full OS-level child isolation for managed subprocesses and PTY sessions:
/// `setsid()` + Linux `PR_SET_PDEATHSIG(SIGKILL)` (with `getppid()` race check)
/// + `oom_score_adj=1000` + `nice=19`.
///
/// Strictly async-signal-safe for use inside `CommandExt::pre_exec`.
#[cfg(unix)]
pub(crate) fn apply_child_work_process_isolation_with_pdeathsig(
    parent_pid: libc::pid_t,
) -> std::io::Result<()> {
    apply_child_work_process_isolation()?;

    #[cfg(target_os = "linux")]
    unsafe {
        if libc::prctl(
            libc::PR_SET_PDEATHSIG,
            libc::SIGKILL as libc::c_ulong,
            0,
            0,
            0,
        ) == -1
        {
            return Err(std::io::Error::last_os_error());
        }
        // Close the fork-to-prctl race window: if the parent died before
        // `PR_SET_PDEATHSIG` was armed, terminate immediately.
        if parent_pid > 0 && libc::getppid() != parent_pid {
            libc::_exit(128 + libc::SIGKILL);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = parent_pid;

    Ok(())
}

/// Execute `spawn_fn(parent_pid)` on a process-lifetime spawner thread so
/// Linux `PR_SET_PDEATHSIG(SIGKILL)` tracks the lifetime of the host process
/// rather than an ephemeral tool worker thread (preventing premature SIGKILL
/// when a PTY session or handed-off command outlives its spawning worker thread).
#[cfg(unix)]
pub(crate) fn spawn_with_process_lifetime<T, F>(spawn_fn: F) -> std::io::Result<T>
where
    T: Send + 'static,
    F: FnOnce(libc::pid_t) -> std::io::Result<T> + Send + 'static,
{
    type SpawnJob = Box<dyn FnOnce(libc::pid_t) + Send + 'static>;

    static SPAWNER: OnceLock<std::sync::mpsc::Sender<SpawnJob>> = OnceLock::new();
    let tx = SPAWNER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SpawnJob>();
        thread::Builder::new()
            .name("tofu-pdeathsig-spawner".to_owned())
            .spawn(move || {
                // SAFETY: `getpid` is always safe and returns the host PID.
                let host_pid = unsafe { libc::getpid() };
                while let Ok(job) = rx.recv() {
                    job(host_pid);
                }
            })
            .expect("failed to start tofu-pdeathsig-spawner thread");
        tx
    });

    let (res_tx, res_rx) = std::sync::mpsc::sync_channel(1);
    tx.send(Box::new(move |parent_pid| {
        let _ = res_tx.send(spawn_fn(parent_pid));
    }))
    .map_err(|_| std::io::Error::other("process spawner thread unavailable"))?;
    res_rx
        .recv()
        .map_err(|_| std::io::Error::other("process spawner channel closed"))?
}

/// Send `signal` to an isolated child process group (`pgid`) via `killpg`.
#[cfg(unix)]
pub(super) fn signal_process_group(pgid: libc::pid_t, signal: libc::c_int) {
    if pgid > 0 {
        // SAFETY: sending a signal to the isolated session/process group we spawned.
        unsafe { libc::killpg(pgid, signal) };
    }
}

/// Returns true if any process in isolated process group `pgid` still exists.
#[cfg(unix)]
pub(crate) fn process_group_has_members(pgid: libc::pid_t) -> bool {
    if pgid <= 0 {
        return false;
    }
    // SAFETY: signal 0 checks whether any member of the process group exists.
    let rc = unsafe { libc::killpg(pgid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Collect live Linux PIDs belonging to isolated `setsid()` session `sid`.
/// Catches descendants that moved into a job-control sub-process-group inside
/// the same session (for example interactive shells running REPL/test children).
#[cfg(target_os = "linux")]
pub(crate) fn session_member_pids(sid: libc::pid_t) -> Vec<libc::pid_t> {
    if sid <= 1 {
        return Vec::new();
    }
    let my_pid = std::process::id() as libc::pid_t;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut members = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<libc::pid_t>() else {
            continue;
        };
        if pid <= 1 || pid == my_pid {
            continue;
        }
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        let Some(rparen) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[rparen + 1..].split_ascii_whitespace();
        let state = fields.next().unwrap_or("");
        if state == "Z" {
            continue;
        }
        let _ppid = fields.next();
        let pgrp = fields.next().and_then(|s| s.parse::<libc::pid_t>().ok());
        let proc_sid = fields.next().and_then(|s| s.parse::<libc::pid_t>().ok());
        if proc_sid == Some(sid) || pgrp == Some(sid) {
            members.push(pid);
        }
    }
    members
}

#[cfg(unix)]
fn signal_session_tree(pgid: libc::pid_t, extra_pgrp: Option<libc::pid_t>, signal: libc::c_int) {
    signal_process_group(pgid, signal);
    if let Some(fg) = extra_pgrp {
        if fg > 1 && fg != pgid {
            signal_process_group(fg, signal);
        }
    }
    #[cfg(target_os = "linux")]
    for pid in session_member_pids(pgid) {
        // SAFETY: `pid` was verified to belong to our isolated `setsid()` session.
        unsafe { libc::kill(pid, signal) };
    }
}

#[cfg(unix)]
fn session_tree_alive(pgid: libc::pid_t, extra_pgrp: Option<libc::pid_t>) -> bool {
    if process_group_has_members(pgid) {
        return true;
    }
    if let Some(fg) = extra_pgrp {
        if fg > 1 && fg != pgid && process_group_has_members(fg) {
            return true;
        }
    }
    #[cfg(target_os = "linux")]
    {
        !session_member_pids(pgid).is_empty()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Reap every surviving process in isolated `setsid()` process group / session
/// `pgid` (and optional PTY foreground process group `extra_pgrp`) via
/// `SIGTERM` -> bounded grace (`REAP_GRACE_MS`) -> `SIGKILL`.
///
/// Fast path: when no member of the process group or session is alive, returns
/// immediately without sleeping.
#[cfg(unix)]
pub(crate) fn reap_session_and_process_group(pgid: libc::pid_t, extra_pgrp: Option<libc::pid_t>) {
    if pgid <= 0 {
        return;
    }
    if !session_tree_alive(pgid, extra_pgrp) {
        return;
    }
    signal_session_tree(pgid, extra_pgrp, libc::SIGTERM);
    let grace_deadline = Instant::now() + Duration::from_millis(REAP_GRACE_MS);
    while session_tree_alive(pgid, extra_pgrp) {
        if Instant::now() >= grace_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(COMMAND_POLL_MS));
    }
    if session_tree_alive(pgid, extra_pgrp) {
        signal_session_tree(pgid, extra_pgrp, libc::SIGKILL);
    }
}

/// RAII process-group reaper guard. Unless explicitly disarmed (for example on
/// clean background handoff), dropping this guard guarantees the entire
/// isolated child process group / session receives `SIGTERM -> SIGKILL` and
/// any owned `Child` is waited on — preventing orphaned subtrees and zombies
/// on normal completion, timeout, cancellation, early return, or panic unwind.
pub struct ProcessGroupReaperGuard {
    #[cfg(unix)]
    pgid: libc::pid_t,
    #[cfg(unix)]
    extra_pgrp: Option<libc::pid_t>,
    child: Option<Child>,
    armed: bool,
}

impl ProcessGroupReaperGuard {
    /// Track an isolated process group (`pgid == pid`) whose `Child` exit wait
    /// is coordinated externally (for example on a waiter thread or handoff path).
    pub fn for_pgid(pid: u32) -> Self {
        Self {
            #[cfg(unix)]
            pgid: pid as libc::pid_t,
            #[cfg(unix)]
            extra_pgrp: None,
            child: None,
            armed: true,
        }
    }

    /// Take ownership of an isolated `Child` spawned with `setsid()` so
    /// `pgid == child.id()`. Dropping this guard kills the entire process
    /// group / session and waits on the direct child.
    pub fn for_child(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = child.id() as libc::pid_t;
        Self {
            #[cfg(unix)]
            pgid,
            #[cfg(unix)]
            extra_pgrp: None,
            child: Some(child),
            armed: true,
        }
    }

    /// Spawn a `Command` inside an isolated `setsid()` + `PR_SET_PDEATHSIG(SIGKILL)`
    /// process group on the process-lifetime spawner thread and return an armed
    /// [`ProcessGroupReaperGuard`] owning the child.
    #[cfg(unix)]
    pub fn spawn_isolated(mut cmd: Command) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt;
        let child = spawn_with_process_lifetime(move |parent_pid| {
            // SAFETY: `apply_child_work_process_isolation_with_pdeathsig` runs
            // strictly async-signal-safe syscalls inside `pre_exec`.
            unsafe {
                cmd.pre_exec(move || apply_child_work_process_isolation_with_pdeathsig(parent_pid));
            }
            cmd.spawn()
        })?;
        Ok(Self::for_child(child))
    }

    #[cfg(unix)]
    pub fn set_extra_pgrp(&mut self, extra_pgrp: Option<libc::pid_t>) {
        self.extra_pgrp = extra_pgrp;
    }

    pub fn pid(&self) -> Option<u32> {
        #[cfg(unix)]
        {
            (self.pgid > 0).then_some(self.pgid as u32)
        }
        #[cfg(not(unix))]
        {
            self.child.as_ref().map(Child::id)
        }
    }

    pub fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    /// Disarm automatic reaping (used only when transferring ownership to a
    /// background tracker).
    pub fn disarm(&mut self) {
        self.armed = false;
    }

    /// Forcefully reap the entire process group / session immediately and
    /// disarm this guard.
    pub fn reap_now(&mut self) -> Option<std::process::ExitStatus> {
        if !self.armed {
            return None;
        }
        self.armed = false;
        let status = if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            {
                let res = reap_process_group_with_extra(&mut child, self.pgid, self.extra_pgrp);
                res.ok()
            }
            #[cfg(not(unix))]
            {
                let _ = child.kill();
                child.wait().ok()
            }
        } else {
            None
        };
        #[cfg(unix)]
        reap_session_and_process_group(self.pgid, self.extra_pgrp);
        status
    }
}

impl Drop for ProcessGroupReaperGuard {
    fn drop(&mut self) {
        let _ = self.reap_now();
    }
}

/// Signal the child's entire process group / session and reap cleanly.
#[cfg(unix)]
pub(super) fn reap_process_group(
    child: &mut Child,
    pgid: libc::pid_t,
) -> std::io::Result<std::process::ExitStatus> {
    reap_process_group_with_extra(child, pgid, None)
}

/// Poll `try_wait` after `SIGKILL` up to `REAP_GRACE_MS`, returning
/// `ErrorKind::TimedOut` if the child stays unreapable (e.g. kernel `D`-state).
#[cfg(unix)]
fn wait_after_sigkill<T>(
    mut try_wait: impl FnMut() -> std::io::Result<Option<T>>,
) -> std::io::Result<T> {
    let grace = Duration::from_millis(REAP_GRACE_MS);
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let deadline = Instant::now() + grace;
    loop {
        if let Some(status) = try_wait()? {
            return Ok(status);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("child did not exit within {REAP_GRACE_MS}ms after SIGKILL"),
            ));
        }
        thread::sleep(poll.min(deadline.saturating_duration_since(now)));
    }
}

#[cfg(unix)]
fn reap_process_group_with_extra(
    child: &mut Child,
    pgid: libc::pid_t,
    extra_pgrp: Option<libc::pid_t>,
) -> std::io::Result<std::process::ExitStatus> {
    signal_session_tree(pgid, extra_pgrp, libc::SIGTERM);
    let grace_deadline = Instant::now() + Duration::from_millis(REAP_GRACE_MS);
    loop {
        if let Some(status) = child.try_wait()? {
            // Ensure no lingering grandchild or sub-process-group member survives.
            signal_session_tree(pgid, extra_pgrp, libc::SIGKILL);
            return Ok(status);
        }
        if Instant::now() >= grace_deadline {
            break;
        }
        thread::sleep(Duration::from_millis(COMMAND_POLL_MS));
    }
    signal_session_tree(pgid, extra_pgrp, libc::SIGKILL);
    let _ = child.kill();
    let pid = child.id();
    let status = match wait_after_sigkill(|| child.try_wait()) {
        Ok(status) => status,
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
            signal_session_tree(pgid, extra_pgrp, libc::SIGKILL);
            let _ = child.kill();
            eprintln!(
                "tofu-core-rs command: child pid={pid} pgid={pgid} did not exit within {REAP_GRACE_MS}ms after SIGKILL; detaching waiter"
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "child pid={pid} pgid={pgid} did not exit within {REAP_GRACE_MS}ms after SIGKILL"
                ),
            ));
        }
        Err(err) => return Err(err),
    };
    signal_session_tree(pgid, extra_pgrp, libc::SIGKILL);
    Ok(status)
}

/// Execute one shell command with full isolation, scrubbed environment,
/// process-group reaping, orthogonal outcome reporting, and optional live
/// `command_control_v1` handoff support.
pub fn execute_command(spec: &CommandSpec, cancel: &CancelToken) -> CommandOutcome {
    execute_shell(spec, cancel, None, None, None, None)
}

/// Select the POSIX-superset shell binary for `run_command` executions.
/// Prefers `bash` (`/bin/bash` or `/usr/bin/bash`) when present so standard
/// agent shell idioms (`set -euo pipefail`, `[[ ... ]]`, `${PIPESTATUS[0]}`)
/// succeed cleanly while preserving full POSIX `/bin/sh` compatibility.
fn preferred_shell_binary() -> &'static str {
    static SHELL: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    SHELL.get_or_init(|| {
        if Path::new("/bin/bash").is_file() {
            "/bin/bash"
        } else if Path::new("/usr/bin/bash").is_file() {
            "/usr/bin/bash"
        } else {
            "/bin/sh"
        }
    })
}

fn execute_shell(
    spec: &CommandSpec,
    cancel: &CancelToken,
    services: Option<super::command_services::CommandServiceLease>,
    background: Option<super::command_background::Prepared>,
    sandbox: Option<&PreparedSandbox>,
    data_root: Option<&Path>,
) -> CommandOutcome {
    let shell_bin = preferred_shell_binary();
    let shell_script = background
        .as_ref()
        .map_or(spec.command.as_str(), |start| start.shell());
    #[cfg(target_os = "macos")]
    let command = if let Some(profile) = sandbox.and_then(PreparedSandbox::seatbelt_profile) {
        if Path::new("/usr/bin/sandbox-exec").is_file() {
            let mut cmd = Command::new("/usr/bin/sandbox-exec");
            cmd.arg("-p")
                .arg(profile)
                .arg(shell_bin)
                .arg("-c")
                .arg(shell_script);
            cmd
        } else {
            let mut cmd = Command::new(shell_bin);
            cmd.arg("-c").arg(shell_script);
            cmd
        }
    } else {
        let mut cmd = Command::new(shell_bin);
        cmd.arg("-c").arg(shell_script);
        cmd
    };
    #[cfg(not(target_os = "macos"))]
    let command = {
        let mut cmd = Command::new(shell_bin);
        cmd.arg("-c").arg(shell_script);
        cmd
    };
    execute_prepared_command_with_background(
        CommandTarget::Owned(command),
        spec,
        cancel,
        false,
        services,
        background,
        sandbox,
        data_root,
    )
}

/// Run one configured Git project gate with literal arguments.
pub fn execute_project_gate(
    configured: &str,
    checkout: &Path,
    base: &str,
    target: &str,
    cancel: &CancelToken,
) -> Result<(), &'static str> {
    const PROJECT_GATE_DEADLINE: Duration = Duration::from_secs(600);
    let workspace = checkout.to_str().ok_or("Verification path is not UTF-8")?;
    let words = tofu_project::shlex_compat::shlex_split(configured)
        .map_err(|_| "Invalid integration gate syntax")?;
    let mut args = words.into_iter().map(|word| {
        word.replace("{base}", base)
            .replace("{target}", target)
            .replace("{workspace}", workspace)
    });
    let program = args
        .next()
        .filter(|program| !program.is_empty())
        .ok_or("Integration gate is empty")?;
    let path = Path::new(&program);
    let mut command = if path.is_relative() && path.components().count() > 1 {
        Command::new(checkout.join(path))
    } else {
        Command::new(path)
    };
    command.args(args);
    let spec = CommandSpec {
        command: String::new(),
        cwd: checkout.to_owned(),
        timeout: Some(PROJECT_GATE_DEADLINE),
        extra_env: BTreeMap::from([
            ("TOFU_INTEGRATION_GATE_BASE_SHA".into(), base.into()),
            ("TOFU_INTEGRATION_GATE_TARGET_SHA".into(), target.into()),
        ]),
        owner_user_id: 0,
        task_id: String::new(),
        tool_call_id: String::new(),
        registry: None,
    };
    let outcome = execute_prepared_command(&mut command, &spec, cancel, true, None);
    if outcome.is_error() {
        return Err("The configured project gate did not pass");
    }
    Ok(())
}

/// Execute an immutable Project Brain checker with the command owner for
/// process-group cleanup, timeouts, and credential scrubbing.
pub fn execute_registered_checker(project: &Path, definition: &Value) -> Value {
    execute_registered_checker_with_cancel(project, definition, &CancelToken::new())
}

pub(super) fn execute_registered_checker_with_cancel(
    project: &Path,
    definition: &Value,
    cancel: &CancelToken,
) -> Value {
    let start = Instant::now();
    let outcome = (|| -> Result<CommandOutcome, &'static str> {
        let root = project
            .canonicalize()
            .map_err(|_| "Project directory is unavailable")?;
        let cwd = definition["cwd"].as_str().unwrap_or(".");
        let cwd = root
            .join(cwd)
            .canonicalize()
            .map_err(|_| "Checker working directory does not exist")?;
        if !cwd.starts_with(&root) || !cwd.is_dir() {
            return Err("Checker working directory must stay inside the project");
        }
        let args = definition["argv"]
            .as_array()
            .ok_or("Checker arguments are missing")?;
        let (program, arguments) = args.split_first().ok_or("Checker program is missing")?;
        let program = Path::new(
            program
                .as_str()
                .filter(|name| !name.is_empty())
                .ok_or("Checker program is invalid")?,
        );
        let mut command = if program.is_relative() && program.components().count() > 1 {
            Command::new(cwd.join(program))
        } else {
            Command::new(program)
        };
        for argument in arguments {
            command.arg(argument.as_str().ok_or("Checker argument is invalid")?);
        }
        let timeout = definition["timeoutMs"]
            .as_u64()
            .filter(|ms| (100..=3_600_000).contains(ms))
            .ok_or("Checker timeout is invalid")?;
        let spec = CommandSpec {
            command: String::new(),
            cwd,
            timeout: Some(Duration::from_millis(timeout)),
            extra_env: BTreeMap::new(),
            owner_user_id: 0,
            task_id: String::new(),
            tool_call_id: String::new(),
            registry: None,
        };
        Ok(execute_prepared_command(
            &mut command,
            &spec,
            cancel,
            true,
            None,
        ))
    })();
    let elapsed = start.elapsed().as_millis().min(i64::MAX as u128) as i64;
    match outcome {
        Ok(outcome) => {
            let output: String = outcome
                .stdout
                .chars()
                .chain(outcome.stderr.chars())
                .take(4000)
                .collect();
            let error = if outcome.timed_out {
                "checker timed out"
            } else if outcome.error_kind.is_some() {
                "checker process could not finish"
            } else {
                ""
            };
            json!({"exit_code":outcome.exit_code,"timed_out":outcome.timed_out,"error":error,
                "output":output,"duration_ms":elapsed})
        }
        Err(error) => {
            json!({"exit_code":null,"timed_out":false,"error":error,"output":"","duration_ms":elapsed})
        }
    }
}

fn validate_changed_json_file(path: &Path, name: &str) -> tofu_project::error::ProjectResult<()> {
    use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
    use tofu_project::error::ProjectError;

    let (file, meta) =
        super::media_provider_exec::open_regular_file_nofollow(path, "changed JSON file").map_err(
            |detail| {
                if detail.starts_with("changed JSON file must not be a symlink") {
                    ProjectError::value(format!("{name}: must not be a symlink"))
                } else if detail.starts_with("changed JSON file must be a regular file") {
                    ProjectError::value(format!("{name}: must be a regular file"))
                } else {
                    ProjectError::value("Cannot open a changed JSON file")
                }
            },
        )?;
    let limit = MAX_FRAME_BODY_BYTES as u64;
    if meta.len() > limit {
        return Err(ProjectError::value(format!(
            "{name}: exceeds maximum size of {MAX_FRAME_BODY_BYTES} bytes"
        )));
    }
    let mut buf = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|_| ProjectError::value("Cannot read a changed JSON file"))?;
    if buf.len() > MAX_FRAME_BODY_BYTES {
        return Err(ProjectError::value(format!(
            "{name}: exceeds maximum size of {MAX_FRAME_BODY_BYTES} bytes"
        )));
    }
    serde_json::from_slice::<serde_json::Value>(&buf)
        .map_err(|error| ProjectError::value(format!("{name}: {error}")))?;
    Ok(())
}

/// Validate a precise Git delta under the same policy for a queued writer,
/// canonical-history reconciliation, and stable promotion.
#[allow(clippy::too_many_arguments)]
pub fn verify_project_integration_gate(
    transaction: &tofu_project::git_lanes_engine::CandidateTransaction,
    base: &str,
    target: &str,
    paths: &[String],
    retained_paths: &[String],
    command: Option<&str>,
    registered: Option<&super::project_checkers::ProjectCheckers<'_>>,
    cancel: &CancelToken,
) -> tofu_project::error::ProjectResult<()> {
    use tofu_core_utils::git_checkpoint::{
        gcp_forbidden_checkpoint_paths, gcp_semantic_gate_paths,
    };
    use tofu_project::error::ProjectError;

    if !gcp_forbidden_checkpoint_paths(retained_paths, false).is_empty() {
        return Err(ProjectError::value("The candidate changes protected paths"));
    }
    transaction.check_changes_from(base, target)?;
    if command.is_none() && !gcp_semantic_gate_paths(paths).is_empty() {
        return Err(ProjectError::value(
            "This revision requires a configured integration test command",
        ));
    }
    let builtin_files = retained_paths
        .iter()
        .filter(|path| {
            [".json", ".js", ".mjs", ".cjs"]
                .iter()
                .any(|suffix| path.ends_with(suffix))
        })
        .collect::<Vec<_>>();
    if command.is_some()
        || registered.is_some_and(|checkers| !checkers.is_empty())
        || !builtin_files.is_empty()
    {
        transaction.check_checkout(target, |checkout| {
            let check_one = |idx: usize, name: &String| -> tofu_project::error::ProjectResult<()> {
                let path = checkout
                    .join(name)
                    .canonicalize()
                    .map_err(|_| ProjectError::value("A changed source file is inaccessible"))?;
                if !path.starts_with(checkout) || !path.is_file() {
                    return Err(ProjectError::value(
                        "A changed source file is outside the verification checkout",
                    ));
                }
                if name.ends_with(".json") {
                    validate_changed_json_file(&path, name)?;
                } else {
                    check_javascript_syntax(checkout, &path, name, idx, cancel)?;
                }
                Ok(())
            };
            if builtin_files.len() <= 1 {
                for (idx, name) in builtin_files.iter().enumerate() {
                    check_one(idx, name)?;
                }
            } else {
                let results = std::thread::scope(|scope| {
                    let handles: Vec<_> = builtin_files
                        .iter()
                        .enumerate()
                        .map(|(idx, name)| scope.spawn(move || check_one(idx, name)))
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle.join().unwrap_or_else(|_| {
                                Err(ProjectError::value(
                                    "Built-in syntax verification worker panicked",
                                ))
                            })
                        })
                        .collect::<Vec<_>>()
                });
                for result in results {
                    result?;
                }
            }
            if let Some(command) = command {
                execute_project_gate(command, checkout, base, target, cancel)
                    .map_err(ProjectError::value)?;
                transaction.require_unchanged_checkout(checkout, target)?;
            }
            if let Some(checkers) = registered {
                checkers.run(checkout, target, cancel, || {
                    transaction.require_unchanged_checkout(checkout, target)
                })?;
            }
            Ok(())
        })?;
    }
    if let Some(checkers) = registered {
        checkers.check_unchanged()?;
    }
    Ok(())
}

fn check_javascript_syntax(
    checkout: &Path,
    source: &Path,
    name: &str,
    index: usize,
    cancel: &CancelToken,
) -> tofu_project::error::ProjectResult<()> {
    use tofu_project::error::ProjectError;
    const JAVASCRIPT_SYNTAX_DEADLINE: Duration = Duration::from_secs(30);
    let extension = if name.ends_with(".cjs") { "cjs" } else { "mjs" };
    let input = checkout
        .join(".git")
        .join(format!("tofu-syntax-{index}.{extension}"));
    std::fs::copy(source, &input)
        .map_err(|_| ProjectError::value("Cannot stage JavaScript syntax input"))?;
    let mut command = Command::new("node");
    command.arg("--check").arg(&input);
    let spec = CommandSpec {
        command: String::new(),
        cwd: checkout.to_owned(),
        timeout: Some(JAVASCRIPT_SYNTAX_DEADLINE),
        extra_env: BTreeMap::new(),
        owner_user_id: 0,
        task_id: String::new(),
        tool_call_id: String::new(),
        registry: None,
    };
    let outcome = execute_prepared_command(&mut command, &spec, cancel, true, None);
    let _ = std::fs::remove_file(&input);
    if outcome.is_error() && outcome.error_kind.as_deref() != Some("spawn_failed") {
        return Err(ProjectError::value(format!(
            "JavaScript syntax check failed for {name}"
        )));
    }
    Ok(())
}

/// Execute an owner-selected binary with literal arguments and the same
/// cancellation, process-group reaping and scrubbed environment as shell tools.
/// This internal entry point creates no Turn command or handoff.
pub fn execute_native_program(
    command: &mut Command,
    timeout: Duration,
    cancel: &CancelToken,
) -> std::io::Result<std::process::Output> {
    execute_native_program_with_env(command, BTreeMap::new(), timeout, cancel)
}

/// Same as [`execute_native_program`] with explicit child environment additions
/// layered on top of the scrubbed environment.
pub(super) fn execute_native_program_with_env(
    command: &mut Command,
    extra_env: BTreeMap<String, String>,
    timeout: Duration,
    cancel: &CancelToken,
) -> std::io::Result<std::process::Output> {
    if !std::path::Path::new(command.get_program()).is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the native program path must be absolute",
        ));
    }
    let cwd = match command.get_current_dir() {
        Some(path) => path.to_owned(),
        None => std::env::current_dir()?,
    };
    let spec = CommandSpec {
        command: String::new(),
        cwd,
        timeout: Some(timeout),
        extra_env,
        owner_user_id: 0,
        task_id: String::new(),
        tool_call_id: String::new(),
        registry: None,
    };
    let outcome = execute_prepared_command(command, &spec, cancel, false, None);
    let failure = if outcome.cancelled || outcome.interrupted {
        Some(std::io::ErrorKind::Interrupted)
    } else if outcome.timed_out {
        Some(std::io::ErrorKind::TimedOut)
    } else if outcome.exit_code.is_none() && outcome.signal.is_none() {
        Some(std::io::ErrorKind::Other)
    } else {
        None
    };
    if let Some(kind) = failure {
        return Err(std::io::Error::new(kind, "native program did not complete"));
    }
    #[cfg(unix)]
    let status = {
        use std::os::unix::process::ExitStatusExt;
        let raw = outcome
            .signal
            .unwrap_or_else(|| outcome.exit_code.unwrap_or(1) << 8);
        std::process::ExitStatus::from_raw(raw)
    };
    #[cfg(windows)]
    let status = {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(outcome.exit_code.unwrap_or(1) as u32)
    };
    Ok(std::process::Output {
        status,
        stdout: outcome.stdout.into_bytes(),
        stderr: outcome.stderr.into_bytes(),
    })
}

enum CommandTarget<'a> {
    Owned(Command),
    Borrowed(&'a mut Command),
}

impl CommandTarget<'_> {
    fn as_mut(&mut self) -> &mut Command {
        match self {
            Self::Owned(cmd) => cmd,
            Self::Borrowed(cmd) => cmd,
        }
    }
}

fn execute_prepared_command(
    cmd: &mut Command,
    spec: &CommandSpec,
    cancel: &CancelToken,
    clean_git_environment: bool,
    services: Option<super::command_services::CommandServiceLease>,
) -> CommandOutcome {
    execute_prepared_command_with_background(
        CommandTarget::Borrowed(cmd),
        spec,
        cancel,
        clean_git_environment,
        services,
        None,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn execute_prepared_command_with_background(
    mut target: CommandTarget<'_>,
    spec: &CommandSpec,
    cancel: &CancelToken,
    clean_git_environment: bool,
    mut services: Option<super::command_services::CommandServiceLease>,
    background: Option<super::command_background::Prepared>,
    sandbox: Option<&PreparedSandbox>,
    data_root: Option<&Path>,
) -> CommandOutcome {
    if cancel.is_cancelled() {
        return CommandOutcome {
            exit_code: None,
            signal: None,
            timed_out: false,
            cancelled: true,
            interrupted: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: Some("cancelled".to_owned()),
            stdout: String::new(),
            stderr: String::new(),
            pid: None,
        };
    }

    for (k, v) in &spec.extra_env {
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            return CommandOutcome {
                exit_code: None,
                signal: None,
                timed_out: false,
                cancelled: false,
                interrupted: false,
                backgrounded: false,
                background_command_id: None,
                error_kind: Some("invalid_environment".to_owned()),
                stdout: String::new(),
                stderr: format!("invalid subprocess environment variable {k:?}"),
                pid: None,
            };
        }
    }

    let mut env = scrubbed_child_environment();
    if clean_git_environment {
        env.retain(|key, _| !key.to_ascii_uppercase().starts_with("GIT_"));
    }
    if spec.extra_env.contains_key("TOFU_TOOLCHAINS")
        && !spec.extra_env.contains_key("TOFU_TOOLCHAINS_MISSING")
    {
        env.remove("TOFU_TOOLCHAINS_MISSING");
    }
    for (k, v) in &spec.extra_env {
        env.insert(k.clone(), v.clone());
    }

    let events = spec
        .registry
        .as_ref()
        .and_then(|registry| {
            registry.command_events(spec.owner_user_id, &spec.task_id, &spec.tool_call_id)
        })
        .filter(|_| background.is_none() && cfg!(target_os = "linux"));
    let disk_capture = background
        .as_ref()
        .is_some_and(|start| start.uses_launch_gate());
    target
        .as_mut()
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(&env)
        .stdin(if events.is_some() || disk_capture {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(if disk_capture {
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stderr(if disk_capture {
            Stdio::null()
        } else {
            Stdio::piped()
        });

    let bind_pdeathsig = background.is_none();
    #[cfg(unix)]
    let spawn_result = {
        use std::os::unix::process::CommandExt;
        #[cfg(target_os = "linux")]
        let workspace_lease = services
            .as_ref()
            .and_then(|lease| lease.workspace.as_ref())
            .map(|workspace| workspace.lease_raw_fd());
        #[cfg(target_os = "linux")]
        let landlock_fd = sandbox.and_then(PreparedSandbox::landlock_fd);
        #[cfg(not(target_os = "linux"))]
        let _ = sandbox;

        let configure_pre_exec = move |cmd: &mut Command, parent_pid: Option<libc::pid_t>| {
            // SAFETY: `apply_child_work_process_isolation[_with_pdeathsig]`, setting
            // the selected flock fd's flags, and `PreparedSandbox::enforce_in_pre_exec`
            // perform strictly async-signal-safe syscalls. The parent owns the
            // descriptors throughout `spawn()`.
            unsafe {
                cmd.pre_exec(move || {
                    if let Some(ppid) = parent_pid {
                        apply_child_work_process_isolation_with_pdeathsig(ppid)?;
                    } else {
                        apply_child_work_process_isolation()?;
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(lease) = workspace_lease {
                        // The shell can outlive a failed runner. Its inherited
                        // reference keeps cutover fenced in that interval.
                        if libc::fcntl(lease, libc::F_SETFD, 0) == -1 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(fd) = landlock_fd {
                        PreparedSandbox::enforce_in_pre_exec(fd)?;
                    }
                    Ok(())
                });
            }
        };

        match target {
            CommandTarget::Owned(mut cmd) if bind_pdeathsig => {
                spawn_with_process_lifetime(move |parent_pid| {
                    configure_pre_exec(&mut cmd, Some(parent_pid));
                    cmd.spawn()
                })
            }
            CommandTarget::Owned(mut cmd) => {
                configure_pre_exec(&mut cmd, None);
                cmd.spawn()
            }
            CommandTarget::Borrowed(cmd) => {
                let parent_pid = bind_pdeathsig.then(|| unsafe { libc::getpid() });
                configure_pre_exec(cmd, parent_pid);
                cmd.spawn()
            }
        }
    };
    #[cfg(not(unix))]
    let spawn_result = {
        let _ = (sandbox, bind_pdeathsig);
        target.as_mut().spawn()
    };

    let mut child = match spawn_result {
        Ok(c) => c,
        Err(err) => {
            return CommandOutcome {
                exit_code: None,
                signal: None,
                timed_out: false,
                cancelled: false,
                interrupted: false,
                backgrounded: false,
                background_command_id: None,
                error_kind: Some("spawn_failed".to_owned()),
                stdout: String::new(),
                stderr: format!("Error starting command: {err}"),
                pid: None,
            };
        }
    };

    let spawned_at = Instant::now();
    let pid = child.id();
    let wake = Arc::new(ForegroundWake::default());
    let pipe_eof_wake = background.is_none().then(|| Arc::clone(&wake));
    let mut pipes_expected: u8 = 0;
    #[cfg(target_os = "linux")]
    let mut previews = [None, None];
    let spill_base = spec
        .extra_env
        .get("TMPDIR")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let safe_call: String = spec
        .tool_call_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let spill_tag = if safe_call.is_empty() {
        format!("pid_{pid}")
    } else {
        format!("{safe_call}_{pid}")
    };
    let stdout_handle = child.stdout.take().map(|pipe| {
        pipes_expected += 1;
        #[cfg(target_os = "linux")]
        let pipe = prompt_pipe(pipe, &mut previews[0], &wake, events.is_some());
        spawn_pipe_drainer_with_spill(
            pipe,
            pipe_eof_wake.clone(),
            MAX_CAPTURE_BYTES,
            Some(spill_base.join(format!("cmd_{spill_tag}_stdout.log"))),
            "stdout",
        )
    });
    let stderr_handle = child.stderr.take().map(|pipe| {
        pipes_expected += 1;
        #[cfg(target_os = "linux")]
        let pipe = prompt_pipe(pipe, &mut previews[1], &wake, events.is_some());
        spawn_pipe_drainer_with_spill(
            pipe,
            pipe_eof_wake,
            MAX_CAPTURE_BYTES,
            Some(spill_base.join(format!("cmd_{spill_tag}_stderr.log"))),
            "stderr",
        )
    });
    if let Some(delivery) = background {
        return delivery.track(spec, cancel, child, stdout_handle, stderr_handle, services);
    }
    let mut pg_reaper = ProcessGroupReaperGuard::for_pgid(pid);
    let _fg_record_guard =
        data_root.and_then(|root| ForegroundCommandRecordGuard::acquire(root, spec, pid));
    #[cfg(target_os = "linux")]
    let mut input = child.stdin.take().and_then(|pipe| {
        let stdin_wake = Arc::clone(&wake);
        super::command_stdin::CommandInput::start(pipe, pid, Arc::new(move || stdin_wake.notify()))
            .ok()
    });

    let interrupt = CancelToken::new();
    let _interrupt_guard = {
        let wake_on_interrupt = Arc::clone(&wake);
        interrupt.on_cancel(move || wake_on_interrupt.notify())
    };
    let handoff = spec.registry.as_ref().map(|registry| {
        let handoff = Arc::new(CommandHandoff::with_wake(Arc::clone(&wake)));
        let request = Arc::clone(&handoff);
        registry.register_foreground_command(
            &spec.task_id,
            &spec.tool_call_id,
            pid,
            interrupt.clone(),
            Arc::new(move |deadline| request.request(deadline)),
        );
        handoff
    });

    #[cfg(unix)]
    let pgid = pid as libc::pid_t;
    #[cfg(unix)]
    let foreground_signal = Arc::new(Mutex::new(true));
    let _cancel_guard = {
        #[cfg(unix)]
        let foreground_signal = Arc::clone(&foreground_signal);
        let wake_on_cancel = Arc::clone(&wake);
        cancel.on_cancel(move || {
            #[cfg(unix)]
            {
                let enabled = foreground_signal.lock().unwrap_or_else(|e| e.into_inner());
                if *enabled && pgid > 0 {
                    // SAFETY: immediate SIGTERM to the isolated process group on cancel.
                    unsafe { libc::kill(-pgid, libc::SIGTERM) };
                }
            }
            wake_on_cancel.notify();
        })
    };

    let deadline = spec.timeout.map(|duration| spawned_at + duration);
    #[cfg(target_os = "linux")]
    let mut auto_handoff_from = spec
        .registry
        .as_ref()
        .filter(|registry| {
            registry
                .active_handoff_delivery(spec.owner_user_id, &spec.task_id)
                .is_some()
        })
        .map(|_| spawned_at);
    #[cfg(not(target_os = "linux"))]
    let mut auto_handoff_from: Option<Instant> = None;
    let mut timed_out = false;
    let mut cancelled = false;
    let mut interrupted = false;
    let final_status: Option<std::process::ExitStatus>;

    // Case A: no background-handoff owner (`spec.registry.is_none()`). Move `child`
    // into a blocking `child.wait()` waiter thread signaling `wake`'s Condvar:
    // 0 ms polling floor, 0 idle wakeups/sec, immediate kernel SIGCHLD delivery.
    if handoff.is_none() {
        let wait_wake = Arc::clone(&wake);
        let waiter = thread::spawn(move || {
            let res = child.wait();
            wait_wake.record_exit(res);
        });
        let mut wait_failed: Option<std::io::Error> = None;
        let mut resolved_status: Option<std::process::ExitStatus> = None;
        let mut waiter_exited = false;
        loop {
            let (seen_seq, _) = wake.snapshot_seq();
            if let Some(res) = wake.take_exit() {
                waiter_exited = true;
                match res {
                    Ok(status) => {
                        if cancel.is_cancelled() {
                            cancelled = true;
                        } else if interrupt.is_cancelled() {
                            interrupted = true;
                        }
                        if cancelled || interrupted {
                            #[cfg(unix)]
                            if pgid > 0 {
                                signal_process_group(pgid, libc::SIGKILL);
                            }
                        }
                        resolved_status = Some(status);
                    }
                    Err(err) => {
                        wait_failed = Some(err);
                    }
                }
                break;
            }
            let now = Instant::now();
            let hit_turn_cancel = cancel.is_cancelled();
            let hit_user_interrupt = !hit_turn_cancel && interrupt.is_cancelled();
            let hit_cancel = hit_turn_cancel || hit_user_interrupt;
            let hit_timeout = deadline.is_some_and(|limit| now >= limit);
            if hit_cancel || hit_timeout {
                if hit_turn_cancel {
                    cancelled = true;
                } else if hit_user_interrupt {
                    interrupted = true;
                } else {
                    timed_out = true;
                }
                #[cfg(unix)]
                {
                    signal_process_group(pgid, libc::SIGTERM);
                    if let Some(res) = wake.wait_for_exit_for(Duration::from_millis(REAP_GRACE_MS))
                    {
                        signal_process_group(pgid, libc::SIGKILL);
                        resolved_status = res.ok();
                        waiter_exited = true;
                    } else {
                        signal_process_group(pgid, libc::SIGKILL);
                        if let Some(res) =
                            wake.wait_for_exit_for(Duration::from_millis(REAP_GRACE_MS))
                        {
                            resolved_status = res.ok();
                            waiter_exited = true;
                        } else {
                            eprintln!(
                                "tofu-core-rs command: child pid={pid} pgid={pgid} did not exit within {REAP_GRACE_MS}ms after SIGKILL; detaching waiter"
                            );
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    loop {
                        let (kill_seq, _) = wake.snapshot_seq();
                        if let Some(res) = wake.take_exit() {
                            resolved_status = res.ok();
                            waiter_exited = true;
                            break;
                        }
                        wake.wait_change(kill_seq, None);
                    }
                }
                break;
            }
            let max_wait = deadline.map(|limit| limit.saturating_duration_since(now));
            wake.wait_change(seen_seq, max_wait);
        }
        if waiter_exited || waiter.is_finished() {
            let _ = waiter.join();
        } else {
            drop(waiter);
        }
        if let Some(err) = wait_failed {
            #[cfg(target_os = "linux")]
            drop(input.take());
            let _ = pg_reaper.reap_now();
            drop(services.take());
            let (stdout, stderr) = collect_pipe_outputs(
                stdout_handle,
                stderr_handle,
                &wake,
                pipes_expected,
                cancelled || cancel.is_cancelled(),
                cancel,
                pid,
            );
            return CommandOutcome {
                exit_code: None,
                signal: None,
                timed_out: false,
                cancelled: cancel.is_cancelled(),
                interrupted: !cancel.is_cancelled() && interrupt.is_cancelled(),
                backgrounded: false,
                background_command_id: None,
                error_kind: Some("wait_failed".to_owned()),
                stdout,
                stderr: format!("{stderr}\nError waiting on command: {err}"),
                pid: Some(pid),
            };
        }
        final_status = resolved_status;
    } else {
        // Case B: interactive foreground turn with `CommandHandoff` (may transfer
        // `child` into `BackgroundCommandHandle`). Event-driven via `ForegroundWake`:
        // pipe EOF, cancel, interrupt, handoff request, stdin reply, and lazy probe
        // results all wake `wake.cv` immediately without a 10 ms polling floor.
        #[cfg(target_os = "linux")]
        let mut stdin_probe_armed = false;
        loop {
            let (seen_seq, pipes_closed) = wake.snapshot_seq();
            let mut try_status = child.try_wait();
            if matches!(try_status, Ok(None))
                && pipes_expected > 0
                && pipes_closed >= pipes_expected
            {
                // Close tiny kernel window between child closing stdout/stderr in
                // `do_exit()` and becoming waitable by `waitpid(WNOHANG)`.
                thread::yield_now();
                try_status = child.try_wait();
            }
            match try_status {
                Ok(Some(status)) => {
                    if cancel.is_cancelled() {
                        cancelled = true;
                    } else if interrupt.is_cancelled() {
                        interrupted = true;
                    }
                    if cancelled || interrupted {
                        #[cfg(unix)]
                        if pgid > 0 {
                            // SAFETY: ensure no background grandchild survives in the cancelled
                            // isolated process group when the leader exits immediately on SIGTERM.
                            unsafe { libc::kill(-pgid, libc::SIGKILL) };
                        }
                    }
                    final_status = Some(status);
                    break;
                }
                Ok(None) => {}
                Err(err) => {
                    #[cfg(target_os = "linux")]
                    drop(input.take());
                    if let Some(handoff) = &handoff {
                        handoff.close();
                    }
                    if let Some(ref reg) = spec.registry {
                        reg.clear_foreground_command(&spec.task_id, pid);
                    }
                    let _ = pg_reaper.reap_now();
                    drop(services.take());
                    let (stdout, stderr) = collect_pipe_outputs(
                        stdout_handle,
                        stderr_handle,
                        &wake,
                        pipes_expected,
                        cancelled || cancel.is_cancelled(),
                        cancel,
                        pid,
                    );
                    return CommandOutcome {
                        exit_code: None,
                        signal: None,
                        timed_out: false,
                        cancelled: cancel.is_cancelled(),
                        interrupted: !cancel.is_cancelled() && interrupt.is_cancelled(),
                        backgrounded: false,
                        background_command_id: None,
                        error_kind: Some("wait_failed".to_owned()),
                        stdout,
                        stderr: format!("{stderr}\nError waiting on command: {err}"),
                        pid: Some(pid),
                    };
                }
            }

            if cancel.is_cancelled() || interrupt.is_cancelled() {
                if cancel.is_cancelled() {
                    cancelled = true;
                } else {
                    interrupted = true;
                }
                #[cfg(unix)]
                {
                    final_status = reap_process_group(&mut child, pgid).ok();
                }
                #[cfg(not(unix))]
                {
                    let _ = child.kill();
                    final_status = child.wait().ok();
                }
                break;
            }

            let now = Instant::now();
            if let Some(limit) = deadline {
                if now >= limit {
                    timed_out = true;
                    #[cfg(unix)]
                    {
                        final_status = reap_process_group(&mut child, pgid).ok();
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = child.kill();
                        final_status = child.wait().ok();
                    }
                    break;
                }
            }

            #[cfg(target_os = "linux")]
            if stdin_probe_armed {
                if let (Some((operation_id, publish)), Some(registry), Some(command_input)) =
                    (&events, &spec.registry, &mut input)
                {
                    let send_event = |kind, mut fields: Value| {
                        if kind == "stdin_request" {
                            fields["command"] = json!(crate::pyjson::py_prefix(
                                &spec.command,
                                crate::engine::session::ARGUMENT_PREVIEW_CHARS
                            ));
                        }
                        publish(kind, fields)
                    };
                    let mut stream = CommandInputEvents {
                        registry: &registry.command_stdin,
                        owner: spec.owner_user_id,
                        operation_id,
                        take_prompt: &|| take_prompt(&previews),
                        publish: &send_event,
                    };
                    if !command_input.tick(&mut stream, cancel, &interrupt) {
                        input = None;
                    }
                }
            }

            let mut next_wake: Option<Duration> =
                deadline.map(|limit| limit.saturating_duration_since(Instant::now()));
            if let Some(start) = auto_handoff_from {
                let auto_due = start + AUTO_BACKGROUND_AFTER;
                let auto_rem = auto_due.saturating_duration_since(Instant::now());
                next_wake = Some(next_wake.map_or(auto_rem, |cur| cur.min(auto_rem)));
            }

            #[cfg(target_os = "linux")]
            if let Some(cmd_input) = input.as_ref() {
                if cmd_input.is_waiting() {
                    if !cmd_input.can_park() {
                        let poll = Duration::from_millis(COMMAND_POLL_MS);
                        next_wake = Some(next_wake.map_or(poll, |cur| cur.min(poll)));
                    }
                    wake.wait_change(seen_seq, next_wake);
                    continue;
                }
            }

            if let (Some(registry), Some(handoff)) = (&spec.registry, &handoff) {
                let state = handoff.state.lock().unwrap_or_else(|e| e.into_inner());
                let now = Instant::now();
                let automatic = automatic_handoff_due(auto_handoff_from, now);
                if automatic || state.is_pending_at(now) {
                    if automatic {
                        auto_handoff_from = None;
                    }
                    // The foreground process and abort hook remain active during staging.
                    drop(state);
                    #[cfg(target_os = "linux")]
                    let prepared = registry
                        .active_handoff_delivery(spec.owner_user_id, &spec.task_id)
                        .map(|delivery| delivery.prepare_handoff(&spec.command, pid, deadline))
                        .transpose();
                    #[cfg(not(target_os = "linux"))]
                    let prepared: std::io::Result<
                        Option<super::command_background::Completion>,
                    > = Ok(None);
                    let mut state = handoff.state.lock().unwrap_or_else(|e| e.into_inner());
                    let mut completion = match prepared {
                        Ok(completion) => completion,
                        Err(error) => {
                            eprintln!("background handoff could not stage the command ({error})");
                            state.closed = true;
                            handoff.changed.notify_all();
                            continue;
                        }
                    };
                    let automatic = automatic && completion.is_some();
                    if (!automatic && !state.is_pending_at(Instant::now()))
                        || !child.try_wait().is_ok_and(|status| status.is_none())
                    {
                        continue;
                    }
                    // Serialize detachment with the Turn's process-group signal hook.
                    #[cfg(unix)]
                    let mut foreground =
                        foreground_signal.lock().unwrap_or_else(|e| e.into_inner());
                    let transfer_deadline = if automatic {
                        deadline
                    } else {
                        let requested_until =
                            state.requested_until.expect("pending handoff deadline");
                        Some(deadline.map_or(requested_until, |limit| limit.min(requested_until)))
                    };
                    if let Some((claimed_at, conversation_id, stop_scope)) = registry
                        .claim_background_command(
                            spec.owner_user_id,
                            &spec.task_id,
                            pid,
                            transfer_deadline,
                        )
                    {
                        #[cfg(unix)]
                        {
                            *foreground = false;
                        }
                        pg_reaper.disarm();
                        let bg_id = if let Some(completion) = completion.as_mut() {
                            completion.accept_handoff();
                            completion.command_id().to_owned()
                        } else {
                            format!("bg-{pid}-{}", spec.tool_call_id)
                        };
                        #[cfg(target_os = "linux")]
                        drop(input.take());
                        registry.register_background_command(
                            BackgroundCommandHandle::spawn_tracker_with_completion(
                                spec.owner_user_id,
                                spec.task_id.clone(),
                                conversation_id,
                                bg_id.clone(),
                                spec.command.clone(),
                                pid,
                                child,
                                stdout_handle,
                                stderr_handle,
                                services.take(),
                                completion,
                                stop_scope,
                            ),
                        );
                        state.completed = Some((claimed_at, bg_id.clone()));
                        state.closed = true;
                        handoff.changed.notify_all();
                        return CommandOutcome {
                            exit_code: None,
                            signal: None,
                            timed_out: false,
                            cancelled: false,
                            interrupted: false,
                            backgrounded: true,
                            background_command_id: Some(bg_id),
                            error_kind: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            pid: Some(pid),
                        };
                    }
                }
            }

            // Only wake on the `COMMAND_POLL_MS` cadence when either:
            // (a) interactive stdin is open with live pipes (so blocked `read(0)`
            //     is detected lazily without spawning a probe thread for fast commands), or
            // (b) pipes already hit EOF while the child remained alive.
            #[cfg(target_os = "linux")]
            let needs_periodic_check =
                (events.is_some() && input.is_some() && pipes_closed < pipes_expected)
                    || (pipes_expected > 0 && pipes_closed >= pipes_expected);
            #[cfg(not(target_os = "linux"))]
            let needs_periodic_check = pipes_expected > 0 && pipes_closed >= pipes_expected;
            if needs_periodic_check {
                let poll = Duration::from_millis(COMMAND_POLL_MS);
                next_wake = Some(next_wake.map_or(poll, |cur| cur.min(poll)));
            }
            wake.wait_change(seen_seq, next_wake);
            #[cfg(target_os = "linux")]
            if events.is_some() && input.is_some() && !stdin_probe_armed {
                let (_, closed_after) = wake.snapshot_seq();
                if closed_after < pipes_expected {
                    stdin_probe_armed = true;
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    drop(input.take());
    if let Some(handoff) = &handoff {
        handoff.close();
    }
    if let Some(ref reg) = spec.registry {
        reg.clear_foreground_command(&spec.task_id, pid);
    }

    // Reap any surviving descendants in this isolated process group / session
    // BEFORE joining pipe drainers so a leaked grandchild holding stdout/stderr
    // open can never stall completion or survive as an orphan process tree.
    let _ = pg_reaper.reap_now();

    drop(services.take());
    let (stdout, stderr) = collect_pipe_outputs(
        stdout_handle,
        stderr_handle,
        &wake,
        pipes_expected,
        cancelled || cancel.is_cancelled(),
        cancel,
        pid,
    );

    let exit_code = final_status.and_then(|s| s.code());
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        final_status.and_then(|s| s.signal())
    };
    #[cfg(not(unix))]
    let signal: Option<i32> = None;

    let error_kind = if cancelled {
        Some("cancelled".to_owned())
    } else if interrupted {
        Some("interrupted".to_owned())
    } else if timed_out {
        Some("timeout".to_owned())
    } else if signal.is_some() {
        Some("signal_exit".to_owned())
    } else if exit_code != Some(0) {
        Some("nonzero_exit".to_owned())
    } else {
        None
    };

    CommandOutcome {
        exit_code,
        signal,
        timed_out,
        cancelled,
        interrupted,
        backgrounded: false,
        background_command_id: None,
        error_kind,
        stdout,
        stderr,
        pid: Some(pid),
    }
}

pub(super) fn requested_command(args: &Value) -> Option<&str> {
    args.get("command")
        .or_else(|| args.get("CommandLine"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub(super) fn requested_timeout(
    args: &Value,
    default_timeout: Option<Duration>,
) -> Option<Duration> {
    args.get("timeout_ms")
        .or_else(|| args.get("timeoutMs"))
        .and_then(Value::as_u64)
        .filter(|&ms| ms > 0)
        .map(Duration::from_millis)
        .or_else(|| {
            args.get("timeout_seconds")
                .or_else(|| args.get("timeout_secs"))
                .or_else(|| args.get("timeout"))
                .and_then(Value::as_f64)
                .filter(|&s| s.is_finite() && s > 0.0)
                .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        })
        .or(default_timeout)
}

/// Dispatch a `run_command` tool call through `ToolPort`.
pub(super) enum CommandDirectory<'a> {
    Project(&'a Path),
    #[cfg(target_os = "linux")]
    Approved {
        directory: tofu_resource_fabric::network::relay_socket::HomeWorkspaceCommand,
        runtimes: &'a std::collections::BTreeSet<String>,
    },
}

#[allow(clippy::too_many_arguments)]
pub fn tool_run_command(
    workspace: &Path,
    owner_user_id: u64,
    task_id: &str,
    tool_call_id: &str,
    registry: Option<Arc<ActiveTurnRegistry>>,
    default_timeout: Option<Duration>,
    scratch_env: Option<[(&'static str, String); 3]>,
    home_resources: Option<&super::web::HomeResourceEndpoint>,
    resource_timeout: Duration,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_run_command_with_background(
        CommandDirectory::Project(workspace),
        owner_user_id,
        task_id,
        tool_call_id,
        registry,
        default_timeout,
        scratch_env,
        home_resources,
        resource_timeout,
        args,
        cancel,
        None,
        false,
        &[],
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn tool_run_command_with_background(
    directory: CommandDirectory<'_>,
    owner_user_id: u64,
    task_id: &str,
    tool_call_id: &str,
    registry: Option<Arc<ActiveTurnRegistry>>,
    default_timeout: Option<Duration>,
    scratch_env: Option<[(&'static str, String); 3]>,
    home_resources: Option<&super::web::HomeResourceEndpoint>,
    resource_timeout: Duration,
    args: &Value,
    cancel: &CancelToken,
    background: Option<super::command_background::Delivery>,
    expose_resource_reviews: bool,
    extra_writable_roots: &[PathBuf],
    data_root: Option<&Path>,
) -> ToolRun {
    if args["background"] == true && background.is_none() {
        return super::command_background::missing_destination();
    }
    let Some(command) = requested_command(args) else {
        return ToolRun::Finished {
            output: "Error: run_command requires command".into(),
            is_error: true,
        };
    };

    let cwd = match &directory {
        #[cfg(target_os = "linux")]
        CommandDirectory::Approved { directory, .. } => directory.directory_path(),
        CommandDirectory::Project(workspace) => match args
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            Some(rel) => match resolve_confined_path(workspace, rel) {
                Ok(path) if path.is_dir() => path,
                Ok(_) => {
                    return ToolRun::Finished {
                        output: format!("Error: cwd {rel:?} is not a directory"),
                        is_error: true,
                    };
                }
                Err(err) => {
                    return ToolRun::Finished {
                        output: format!("Error: invalid cwd {rel:?}: {err}"),
                        is_error: true,
                    };
                }
            },
            None => workspace.to_path_buf(),
        },
    };

    let timeout = requested_timeout(args, default_timeout);

    let mut extra_env = BTreeMap::new();
    if let Some(env_obj) = args.get("env").and_then(Value::as_object) {
        for (k, v) in env_obj {
            if let Some(vs) = v.as_str() {
                extra_env.insert(k.clone(), vs.to_owned());
            }
        }
    }
    // The managed scratch always wins: a model-supplied TMPDIR must not send
    // build artifacts back to the host's `/tmp` or `/dev/shm`.
    if let Some(env) = scratch_env {
        for (key, value) in env {
            extra_env.insert(key.to_owned(), value);
        }
    }

    // Project-declared persistent toolchains (`tofu.toolchains.json`) load
    // automatically for every project command before entry; malformed registries
    // refuse to start, while missing toolchain locations record
    // `TOFU_TOOLCHAINS_MISSING` and emit exit-127 notices.
    let missing_toolchains = match &directory {
        CommandDirectory::Project(workspace) => {
            let tmp_roots = default_toolchain_tmp_roots(&extra_env);
            match apply_project_toolchains_with_tmp_roots(workspace, &mut extra_env, &tmp_roots) {
                Ok(missing) => missing,
                Err(reason) => return ToolRun::RefusedBeforeEntry { reason },
            }
        }
        #[cfg(target_os = "linux")]
        CommandDirectory::Approved { .. } => None,
    };

    #[cfg(target_os = "linux")]
    let check_toolchains = |directory: &CommandDirectory<'_>,
                            environment: &BTreeMap<String, String>| {
        match directory {
            CommandDirectory::Project(_) => Ok(()),
            CommandDirectory::Approved {
                directory,
                runtimes,
            } => {
                let inherited = &directory.inherited_requirements().runtimes;
                let required = if inherited.is_empty() {
                    runtimes
                } else {
                    inherited
                };
                tofu_resource_fabric::toolchain_discovery::check_home(
                    required,
                    &cwd,
                    environment.get("PATH").map(String::as_str),
                )
            }
        }
    };

    let requested_services = args.get("services");
    #[cfg(target_os = "linux")]
    let inherited_services = match &directory {
        CommandDirectory::Approved { directory, .. }
            if !directory.inherited_requirements().services.is_empty() =>
        {
            Some(serde_json::json!(
                directory.inherited_requirements().services
            ))
        }
        _ => None,
    };
    #[cfg(target_os = "linux")]
    let requested_services = requested_services.or(inherited_services.as_ref());
    let services = match super::command_services::bind(
        requested_services,
        &mut extra_env,
        home_resources,
        resource_timeout,
        cancel,
    ) {
        Ok(services) => services,
        Err(_) if cancel.is_cancelled() => return ToolRun::Cancelled { entered: false },
        Err(error) => {
            let reviews = error.get_ref().and_then(|source|
                source.downcast_ref::<tofu_resource_fabric::workspace_execution::CommandServiceReviews>());
            let reason = match reviews.filter(|_| expose_resource_reviews) {
                Some(reviews) => {
                    #[cfg(target_os = "linux")]
                    if let Err(reason) = check_toolchains(&directory, &extra_env) {
                        return ToolRun::RefusedBeforeEntry { reason };
                    }
                    reviews.refusal().to_string()
                }
                None => format!("Command network setup was refused: {error}"),
            };
            return ToolRun::RefusedBeforeEntry { reason };
        }
    };
    #[cfg(target_os = "linux")]
    if let Err(reason) = check_toolchains(&directory, &extra_env) {
        return ToolRun::RefusedBeforeEntry { reason };
    }
    let workspace_root = match &directory {
        #[cfg(target_os = "linux")]
        CommandDirectory::Approved { directory, .. } => directory.directory_path(),
        CommandDirectory::Project(workspace) => workspace.to_path_buf(),
    };
    #[cfg(target_os = "linux")]
    let services = match directory {
        CommandDirectory::Project(_) => services,
        CommandDirectory::Approved { directory, .. } => {
            let mut lease = services.unwrap_or_default();
            lease.workspace = Some(directory);
            Some(lease)
        }
    };

    // 1. Static shell safety analyzers (`dangerous_cmd`, `delete_guard`, `git_guard`).
    if let Some(reason) = evaluate_static_command_guards_with_roots(
        command,
        &cwd,
        &workspace_root,
        extra_writable_roots,
    ) {
        return ToolRun::RefusedBeforeEntry { reason };
    }

    // 2. Zero-fork fast paths for pure safe `ls` / `find` commands when no
    //    custom env, services, or background handoff are requested.
    if background.is_none()
        && requested_services.is_none()
        && args.get("env").is_none()
        && !cancel.is_cancelled()
    {
        if let Some(fast_run) = try_readonly_shell_fast_path(command, &cwd, &workspace_root) {
            return fast_run;
        }
    }

    // 3. `grep` -> `rg` redirection (+ FUSE timeout circuit) & `.tofu_trash` rm guard.
    let (rewritten_command, grep_circuit_target) =
        match prepare_rewritten_shell_command(command, &cwd, &workspace_root, owner_user_id) {
            Ok(pair) => pair,
            Err(reason) => return ToolRun::RefusedBeforeEntry { reason },
        };

    // 3b. Isolate Python bytecode cache writes and classify proven uv/pip installs.
    let pycache_writable = apply_pycache_policy(
        &rewritten_command,
        &workspace_root,
        owner_user_id,
        &mut extra_env,
        data_root,
    );
    let package_registry = classify_package_registry_command(&rewritten_command, &extra_env, &cwd);

    let background = match background
        .map(|delivery| delivery.prepare(&rewritten_command))
        .transpose()
    {
        Ok(start) => start,
        Err(error) => {
            return ToolRun::RefusedBeforeEntry {
                reason: format!("Cannot prepare durable background command: {error}"),
            }
        }
    };

    // 4. Lightweight OS-level kernel sandbox (Linux Landlock / macOS Seatbelt).
    let mut sandbox_writable: Vec<PathBuf> = extra_writable_roots.to_vec();
    if let Some(tmpdir) = extra_env.get("TMPDIR").filter(|s| !s.is_empty()) {
        sandbox_writable.push(PathBuf::from(tmpdir));
    }
    if let Some(pycache_dir) = pycache_writable {
        sandbox_writable.push(pycache_dir);
    }
    if cwd != workspace_root {
        sandbox_writable.push(cwd.clone());
    }
    // Grant write access strictly to this command's private `0o700` background record
    // directory so the supervisor shell can write `stdout.log`, `stderr.log`, `exit_code`,
    // `stop_ready`, and `stop_requested` even when `data_root` is outside `workspace_root`.
    #[cfg(target_os = "linux")]
    if let Some(ref prepared) = background {
        sandbox_writable.push(prepared.record_dir().to_path_buf());
    }
    let sandbox_policy = SandboxPolicy::for_workspace(workspace_root, sandbox_writable);
    let prepared_sandbox = PreparedSandbox::prepare(&sandbox_policy);

    let spec = CommandSpec {
        command: rewritten_command,
        cwd,
        timeout,
        extra_env,
        owner_user_id,
        task_id: task_id.to_owned(),
        tool_call_id: tool_call_id.to_owned(),
        registry,
    };

    let directly_backgrounded = background.is_some();
    let outcome = execute_shell(
        &spec,
        cancel,
        services,
        background,
        Some(&prepared_sandbox),
        data_root,
    );
    if let Some(target_key) = grep_circuit_target {
        let now = epoch_seconds_now();
        let owner_key = owner_user_id.to_string();
        let mut circuit = global_grep_circuit()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if outcome.timed_out {
            circuit.record_timeout(Some(owner_key.as_str()), &target_key, None, now, 60.0, 256);
        } else if outcome.exit_code == Some(0) || outcome.exit_code == Some(1) {
            circuit.record_success(Some(owner_key.as_str()), &target_key, None);
        }
    }
    if outcome.cancelled && cancel.is_cancelled() {
        return ToolRun::Cancelled { entered: true };
    }
    let mut output = outcome.format_tool_output(command);
    if let Some(code) = outcome.exit_code {
        for notice in tofu_project::toolchains_core::missing_toolchain_notices(
            missing_toolchains.as_deref(),
            i64::from(code),
        ) {
            output.push_str(&format!("\n[toolchain notice] {notice}"));
        }
    }
    if outcome.is_error() {
        if let Some(pkg) = package_registry.filter(|p| !p.kind.is_empty()) {
            output.push_str(&format!(
                "\n[package registry: {} index={}]",
                pkg.kind, pkg.index_url
            ));
        }
    }
    if directly_backgrounded && outcome.backgrounded {
        // Background receipt `[backgrounded: command_id=... pid=...]` is already
        // emitted cleanly by `format_tool_output`; no redundant JSON footer.
    }
    ToolRun::Finished {
        output,
        is_error: outcome.is_error(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_background_without_saved_turn_is_refused_before_entry() {
        let run = tool_run_command(
            Path::new("/"),
            7,
            "request",
            "call",
            None,
            None,
            None,
            None,
            Duration::from_secs(1),
            &json!({"command":"exit 7","background":true}),
            &CancelToken::new(),
        );
        let ToolRun::RefusedBeforeEntry { reason } = run else {
            panic!("background command entered without a completion destination: {run:?}");
        };
        assert!(
            reason.contains("no_saved_conversation"),
            "expected no_saved_conversation refusal, got {reason}"
        );
        assert!(
            !reason.trim_start().starts_with('{'),
            "tool refusal should be concise semantic text, not raw JSON: {reason}"
        );
    }

    #[test]
    fn automatic_handoff_counts_120_seconds_from_the_actual_spawn() {
        let spawned_at = Instant::now();
        assert!(!automatic_handoff_due(Some(spawned_at), spawned_at));
        assert!(!automatic_handoff_due(
            None,
            spawned_at + Duration::from_secs(121)
        ));
        assert!(!automatic_handoff_due(
            Some(spawned_at),
            spawned_at + Duration::from_millis(119_999)
        ));
        assert!(automatic_handoff_due(
            Some(spawned_at),
            spawned_at + Duration::from_secs(120)
        ));
    }

    #[test]
    fn expired_handoff_wait_cannot_detach_a_command() {
        let handoff = CommandHandoff::default();
        let deadline = Instant::now() + Duration::from_millis(20);
        assert_eq!(handoff.request(deadline), None);
        let state = handoff.state.lock().unwrap();
        assert!(!state.is_pending_at(Instant::now()));
    }

    #[test]
    fn static_guards_refuse_dangerous_delete_and_destructive_git() {
        let dir = std::env::temp_dir().join(format!("tofu-cmd-guard-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // 1. dangerous_cmd
        let run = tool_run_command(
            &dir,
            7,
            "t1",
            "c1",
            None,
            None,
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "mkfs.ext4 /dev/sda1"}),
            &CancelToken::new(),
        );
        assert!(
            matches!(run, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("dangerous-command-guard")),
            "expected dangerous_cmd refusal, got {run:?}"
        );

        // 2. delete_guard (abstract shell interpreter resolves variable target `/`)
        let run = tool_run_command(
            &dir,
            7,
            "t1",
            "c2",
            None,
            None,
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "T=/; rm -rf \"$T\""}),
            &CancelToken::new(),
        );
        assert!(
            matches!(run, ToolRun::RefusedBeforeEntry { .. }),
            "expected delete_guard refusal, got {run:?}"
        );

        // 3. git_guard blocks unacknowledged destructive reset
        let run = tool_run_command(
            &dir,
            7,
            "t1",
            "c3",
            None,
            None,
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "git reset --hard HEAD~1"}),
            &CancelToken::new(),
        );
        let ToolRun::RefusedBeforeEntry { reason } = run else {
            panic!("expected git_guard refusal, got {run:?}");
        };
        assert!(
            reason.contains("git_guard"),
            "expected git_guard semantic refusal, got {reason}"
        );
        assert!(
            !reason.trim_start().starts_with('{'),
            "git_guard refusal should be clean semantic text, not raw JSON: {reason}"
        );

        // 4. Safe `ls` fast-path runs without spawning a shell and returns sorted files
        std::fs::write(dir.join("beta.txt"), "b").unwrap();
        std::fs::write(dir.join("alpha.txt"), "a").unwrap();
        let ls_run = tool_run_command(
            &dir,
            7,
            "t1",
            "c4",
            None,
            None,
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "ls"}),
            &CancelToken::new(),
        );
        let ToolRun::Finished { output, is_error } = ls_run else {
            panic!("expected ls fast path, got {ls_run:?}");
        };
        assert!(!is_error);
        assert!(output.contains("alpha.txt\nbeta.txt"));

        // 5. Output cleaning strips ANSI escapes and folds repetitive progress/log lines
        let noisy_stdout = (0..12)
            .map(|i| {
                format!("\x1b[32mstep {i:02} completed cleanly in 12ms with 1024 bytes\x1b[0m\n")
            })
            .collect::<String>();
        let ansi = CommandOutcome {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            interrupted: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout: noisy_stdout,
            stderr: String::new(),
            pid: Some(1),
        };
        let rendered = ansi.format_tool_output("echo PASS");
        assert!(rendered.contains("step 00 completed"));
        assert!(!rendered.contains("\x1b[32m"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn project_toolchains_autoload_env_missing_notice_and_malformed_refusal() {
        let base = std::env::temp_dir().join(format!(
            "tofu-tc-autoload-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&base).unwrap();

        // 1. Valid persistent toolchain (`/usr`) automatically loads PATH, env, and TOFU_TOOLCHAINS.
        let proj_valid = base.join("valid");
        std::fs::create_dir_all(&proj_valid).unwrap();
        std::fs::write(
            proj_valid.join("tofu.toolchains.json"),
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "toolchains": {
                    "sys-usr": {
                        "location": "/usr",
                        "path": ["bin"],
                        "env": {"TOFU_TC_MARKER": "{location}/share"},
                        "provides": ["env"],
                        "install": "true"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let run = tool_run_command(
            &proj_valid,
            7,
            "t-tc-1",
            "c-tc-1",
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "printf '%s|%s|%s\n' \"$TOFU_TOOLCHAINS\" \"$TOFU_TC_MARKER\" \"$PATH\""}),
            &CancelToken::new(),
        );
        let ToolRun::Finished { output, is_error } = run else {
            panic!("expected valid toolchain command to finish, got {run:?}");
        };
        assert!(!is_error, "command failed: {output}");
        assert!(
            output.contains("sys-usr|/usr/share|/usr/bin:"),
            "expected toolchain PATH and env in child output, got: {output}"
        );

        // 2. Custom executable in a project toolchain bin directory resolves on PATH.
        let proj_custom = base.join("custom");
        let custom_tc = proj_custom.join("persistent-tc");
        let custom_bin = custom_tc.join("bin");
        std::fs::create_dir_all(&custom_bin).unwrap();
        let script_path = custom_bin.join("tofu-custom-tc-probe");
        std::fs::write(
            &script_path,
            "#!/bin/sh\nprintf 'CUSTOM_OK:%s\n' \"$CUSTOM_TC_VAR\"\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script_path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script_path, perms).unwrap();
        }
        std::fs::write(
            proj_custom.join("tofu.toolchains.json"),
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "toolchains": {
                    "custom-tc": {
                        "location": custom_tc.to_string_lossy(),
                        "path": ["bin"],
                        "env": {"CUSTOM_TC_VAR": "{location}/data"},
                        "provides": ["tofu-custom-tc-probe"],
                        "install": "echo install custom"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut custom_env = BTreeMap::new();
        let missing = apply_project_toolchains_with_tmp_roots(
            &proj_custom,
            &mut custom_env,
            &["/tmp".into(), "/var/tmp".into(), "/dev/shm".into()],
        )
        .expect("custom persistent toolchain should load");
        assert_eq!(missing, None);
        assert_eq!(
            custom_env.get("TOFU_TOOLCHAINS").map(String::as_str),
            Some("custom-tc")
        );
        let spec = CommandSpec {
            command: "tofu-custom-tc-probe".into(),
            cwd: proj_custom.clone(),
            timeout: Some(Duration::from_secs(5)),
            extra_env: custom_env,
            owner_user_id: 7,
            task_id: "t-tc-custom".into(),
            tool_call_id: "c-tc-custom".into(),
            registry: None,
        };
        let custom_outcome = execute_command(&spec, &CancelToken::new());
        assert_eq!(custom_outcome.exit_code, Some(0));
        assert!(
            custom_outcome
                .stdout
                .contains(&format!("CUSTOM_OK:{}/data", custom_tc.display())),
            "unexpected custom toolchain stdout: {}",
            custom_outcome.stdout
        );

        // 3. Missing toolchain skips cleanly, sets TOFU_TOOLCHAINS_MISSING, and emits exit-127 notice.
        let proj_missing = base.join("missing");
        std::fs::create_dir_all(&proj_missing).unwrap();
        std::fs::write(
            proj_missing.join("tofu.toolchains.json"),
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "toolchains": {
                    "missing-tex": {
                        "location": "/nonexistent/tofu-persistent-tex-9999",
                        "path": ["bin"],
                        "provides": ["pdflatex"],
                        "install": "echo install-tex"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let run_missing = tool_run_command(
            &proj_missing,
            7,
            "t-tc-2",
            "c-tc-2",
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "tofu_nonexistent_binary_127_probe"}),
            &CancelToken::new(),
        );
        let ToolRun::Finished { output, is_error } = run_missing else {
            panic!("expected exit-127 run to finish, got {run_missing:?}");
        };
        assert!(is_error);
        assert!(
            output.contains("[exit code: 127]"),
            "expected exit code 127: {output}"
        );
        assert!(
            output.contains("[toolchain notice]")
                && output.contains("toolchain missing-tex declared in tofu.toolchains.json")
                && output.contains("toolchains.missing-tex.install"),
            "expected missing toolchain notice on exit 127, got: {output}"
        );

        // 4. Temporary location (`/tmp/...`) refuses before entry.
        let proj_tmp = base.join("tmp-loc");
        std::fs::create_dir_all(&proj_tmp).unwrap();
        std::fs::write(
            proj_tmp.join("tofu.toolchains.json"),
            serde_json::to_string_pretty(&json!({
                "version": 1,
                "toolchains": {
                    "ephemeral": {
                        "location": "/tmp/ephemeral-tc",
                        "install": "true"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let run_tmp = tool_run_command(
            &proj_tmp,
            7,
            "t-tc-3",
            "c-tc-3",
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "echo should-not-run"}),
            &CancelToken::new(),
        );
        assert!(
            matches!(run_tmp, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("Fix tofu.toolchains.json")),
            "expected temp-root toolchain refusal, got {run_tmp:?}"
        );

        // 5. Malformed JSON refuses before entry even for fast-path commands.
        let proj_bad = base.join("malformed");
        std::fs::create_dir_all(&proj_bad).unwrap();
        std::fs::write(proj_bad.join("tofu.toolchains.json"), "{not valid json").unwrap();
        let run_bad = tool_run_command(
            &proj_bad,
            7,
            "t-tc-4",
            "c-tc-4",
            None,
            Some(Duration::from_secs(5)),
            None,
            None,
            Duration::from_secs(1),
            &json!({"command": "ls"}),
            &CancelToken::new(),
        );
        assert!(
            matches!(run_bad, ToolRun::RefusedBeforeEntry { ref reason } if reason.contains("Error starting command:") && reason.contains("Fix tofu.toolchains.json")),
            "expected malformed registry refusal before entry, got {run_bad:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ansi_cr_normalization_preserves_structured_output_and_hardens_network_and_pycache() {
        // 1. Short ANSI + CR overwrite (<200 chars) is normalized cleanly without raw escapes.
        let short_ansi = CommandOutcome {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            interrupted: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout: "Epoch 12%\rEpoch 100%\x1b[32m OK\x1b[0m\n".into(),
            stderr: String::new(),
            pid: Some(1),
        };
        let rendered = short_ansi.format_tool_output("train");
        assert!(rendered.contains("Epoch 100% OK"), "got: {rendered}");
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains("12%"));

        // 2. Plain structured TSV/JSON without terminal controls preserves tabs verbatim.
        let structured = CommandOutcome {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
            interrupted: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: None,
            stdout: "col1\tcol2\n{\"ok\":true}\n".into(),
            stderr: String::new(),
            pid: Some(1),
        };
        let rendered_structured = structured.format_tool_output("query");
        assert!(
            rendered_structured.contains("col1\tcol2\n{\"ok\":true}\n"),
            "tabs/JSON must not be altered: {rendered_structured:?}"
        );

        // 3. download_intent refuses ambiguous cookie-authenticated pipeline downloads.
        let dir = std::env::temp_dir().join(format!("tofu-hardening-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let refusal = evaluate_static_command_guards(
            "curl -b cookies.txt -o report.pdf https://example.invalid/a.pdf | cat",
            &dir,
            &dir,
        );
        assert!(
            refusal
                .as_deref()
                .is_some_and(|msg| msg.contains("[download-guard]")),
            "expected download-guard refusal, got {refusal:?}"
        );

        // 4. network_probe hardens HTTP probes and curl/wget file transfers.
        let (probe_rw, _) =
            prepare_rewritten_shell_command("curl -sS https://example.com/health", &dir, &dir, 7)
                .unwrap();
        assert_eq!(probe_rw, "curl -q -sS https://example.com/health");
        let (xfer_rw, _) = prepare_rewritten_shell_command(
            "curl -sSL https://example.com/a.tar.gz -o a.tar.gz",
            &dir,
            &dir,
            7,
        )
        .unwrap();
        assert!(
            xfer_rw.starts_with(tofu_project::network_probe::CURL_FILE_ENV_PREFIX)
                && xfer_rw.contains("curl -q -sSL"),
            "expected hardened transfer rewrite, got: {xfer_rw}"
        );

        // 5. pycache_policy isolates PYTHONPYCACHEPREFIX under TMPDIR for Python scripts.
        let tmp_scratch = dir.join("scratch");
        std::fs::create_dir_all(&tmp_scratch).unwrap();
        let mut py_env = BTreeMap::from([(
            "TMPDIR".to_owned(),
            tmp_scratch.to_string_lossy().into_owned(),
        )]);
        let pycache = apply_pycache_policy("python3 train.py", &dir, 7, &mut py_env, None);
        assert!(pycache.is_some(), "expected pycache dir to be provisioned");
        assert!(
            py_env
                .get("PYTHONPYCACHEPREFIX")
                .is_some_and(|p| p.contains("tofu-pycache/ns-")),
            "unexpected PYTHONPYCACHEPREFIX: {:?}",
            py_env.get("PYTHONPYCACHEPREFIX")
        );

        // 6. package_network classifies config-neutral uv/pip installs against clean env
        //    and treats proxied environments as opaque.
        let pkg = classify_package_registry_command_with_env(
            "uv pip install --no-config 'requests>=2.31'",
            &std::collections::HashMap::new(),
            &dir,
        )
        .expect("expected package registry classification");
        assert_eq!(pkg.kind, "package:uv:pip");
        assert_eq!(pkg.index_url, "https://pypi.org/simple");

        let proxied_env = std::collections::HashMap::from([(
            "HTTPS_PROXY".to_owned(),
            "http://proxy.internal:8080".to_owned(),
        )]);
        let opaque_pkg = classify_package_registry_command_with_env(
            "uv pip install --no-config 'requests>=2.31'",
            &proxied_env,
            &dir,
        )
        .expect("expected handled opaque classification");
        assert!(opaque_pkg.handled);
        assert!(opaque_pkg.kind.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_command_with_setsid_grandchild_holding_stdout_returns_bounded() {
        use crate::engine::resident::ActiveTurnRegistration;

        struct CleanupDir {
            dir: PathBuf,
            pid_file: PathBuf,
        }
        impl Drop for CleanupDir {
            fn drop(&mut self) {
                if let Ok(raw) = std::fs::read_to_string(&self.pid_file) {
                    if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                        if pid > 1 {
                            // SAFETY: kill the test-owned `setsid` grandchild so no orphan survives.
                            unsafe { libc::kill(pid, libc::SIGKILL) };
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let make_dir = |tag: &str| {
            let dir = std::env::temp_dir().join(format!(
                "tofu-setsid-pipe-{tag}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let pid_file = dir.join("gc.pid");
            CleanupDir { dir, pid_file }
        };

        let cmd = "printf 'before-cancel-out\\n'; printf 'before-cancel-err\\n' >&2; \
                   setsid sh -c 'echo $$ > gc.pid.tmp && mv gc.pid.tmp gc.pid && touch ready && exec sleep 5' 2>/dev/null & \
                   sleep 10";
        let bound = Duration::from_millis(REAP_GRACE_MS * 10);

        // 1. Case A (`registry: None`): cancelled command detaches blocked stdout drainer within REAP_GRACE_MS
        //    while still collecting stderr (closed when child exited).
        {
            let cleanup = make_dir("case-a");
            let ready = cleanup.dir.join("ready");
            let cancel = CancelToken::new();
            let spec = CommandSpec {
                command: cmd.to_owned(),
                cwd: cleanup.dir.clone(),
                timeout: Some(Duration::from_secs(10)),
                extra_env: BTreeMap::new(),
                owner_user_id: 7,
                task_id: "task-setsid-a".into(),
                tool_call_id: "call-setsid-a".into(),
                registry: None,
            };
            let cancel_clone = cancel.clone();
            let handle = thread::spawn(move || execute_command(&spec, &cancel_clone));
            let wait_ready = Instant::now() + Duration::from_secs(5);
            while !ready.is_file() {
                assert!(
                    Instant::now() < wait_ready,
                    "setsid grandchild did not become ready"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let cancel_started = Instant::now();
            assert!(cancel.cancel("planned_restart"));
            let outcome = handle.join().unwrap();
            let elapsed = cancel_started.elapsed();
            assert!(
                elapsed < bound,
                "Case A cancelled command hung waiting on setsid grandchild stdout for {elapsed:?} (bound {bound:?})"
            );
            assert!(outcome.cancelled, "{outcome:?}");
            assert_eq!(outcome.error_kind.as_deref(), Some("cancelled"));
            assert!(
                outcome.stderr.contains("before-cancel-err"),
                "closed stderr stream should still be drained: {:?}",
                outcome.stderr
            );
        }

        // 2. Case B (`tool_run_command` with `registry: Some(...)`): also returns promptly on cancel.
        {
            let cleanup = make_dir("case-b");
            let ready = cleanup.dir.join("ready");
            let registry = ActiveTurnRegistry::new();
            let cancel = CancelToken::new();
            let _turn = registry
                .register(ActiveTurnRegistration {
                    owner_user_id: 7,
                    task_id: "task-setsid-b".into(),
                    conversation_id: "conv-setsid-b".into(),
                    turn_id: "turn-setsid-b".into(),
                    attempt_id: "attempt-setsid-b".into(),
                    status: "running".into(),
                    cancel: cancel.clone(),
                    pid: None,
                })
                .unwrap();
            let dir_clone = cleanup.dir.clone();
            let registry_clone = Arc::clone(&registry);
            let cancel_clone = cancel.clone();
            let handle = thread::spawn(move || {
                tool_run_command(
                    &dir_clone,
                    7,
                    "task-setsid-b",
                    "call-setsid-b",
                    Some(registry_clone),
                    Some(Duration::from_secs(10)),
                    None,
                    None,
                    Duration::from_secs(1),
                    &json!({ "command": cmd }),
                    &cancel_clone,
                )
            });
            let wait_ready = Instant::now() + Duration::from_secs(5);
            while !ready.is_file() || !registry.task_has_live_commands("task-setsid-b") {
                assert!(
                    Instant::now() < wait_ready,
                    "Case B setsid grandchild did not become ready"
                );
                thread::sleep(Duration::from_millis(10));
            }
            let cancel_started = Instant::now();
            assert!(cancel.cancel("planned_restart"));
            let run = handle.join().unwrap();
            let elapsed = cancel_started.elapsed();
            assert!(
                elapsed < bound,
                "Case B cancelled command hung waiting on setsid grandchild stdout for {elapsed:?} (bound {bound:?})"
            );
            assert!(
                matches!(run, ToolRun::Cancelled { entered: true }),
                "expected Cancelled {{ entered: true }}, got {run:?}"
            );
        }

        // 3. Normal non-cancelled exit still drains full stdout and stderr to EOF without truncation.
        {
            let cleanup = make_dir("normal");
            let spec = CommandSpec {
                command: "printf 'line-1\\nline-2\\n'; printf 'err-1\\nerr-2\\n' >&2".to_owned(),
                cwd: cleanup.dir.clone(),
                timeout: Some(Duration::from_secs(5)),
                extra_env: BTreeMap::new(),
                owner_user_id: 7,
                task_id: "task-normal".into(),
                tool_call_id: "call-normal".into(),
                registry: None,
            };
            let outcome = execute_command(&spec, &CancelToken::new());
            assert_eq!(outcome.exit_code, Some(0), "{outcome:?}");
            assert!(!outcome.cancelled);
            assert_eq!(outcome.stdout, "line-1\nline-2\n");
            assert_eq!(outcome.stderr, "err-1\nerr-2\n");
        }

        // 4. Case A post-SIGKILL wait helper returns None promptly when no exit arrives.
        {
            let wake = ForegroundWake::default();
            let started = Instant::now();
            assert!(wake
                .wait_for_exit_for(Duration::from_millis(REAP_GRACE_MS))
                .is_none());
            let elapsed = started.elapsed();
            assert!(
                elapsed >= Duration::from_millis(REAP_GRACE_MS / 2) && elapsed < bound,
                "wait_for_exit_for elapsed {elapsed:?} outside expected bound"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn collect_pipe_outputs_cancels_mid_wait_after_normal_exit() {
        use std::sync::mpsc;

        struct Cleanup {
            dir: PathBuf,
            gc_pid: PathBuf,
        }
        impl Drop for Cleanup {
            fn drop(&mut self) {
                if let Ok(raw) = std::fs::read_to_string(&self.gc_pid) {
                    if let Ok(pid) = raw.trim().parse::<i32>() {
                        if pid > 0 {
                            // SAFETY: best-effort cleanup of test's setsid grandchild.
                            unsafe {
                                libc::kill(-pid, libc::SIGKILL);
                                libc::kill(pid, libc::SIGKILL);
                            }
                        }
                    }
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "tofu-midwait-pipe-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cleanup = Cleanup {
            gc_pid: dir.join("gc.pid"),
            dir: dir.clone(),
        };
        let ready = dir.join("ready");
        let parent_pid_file = dir.join("parent.pid");
        let cmd = "echo $$ > parent.pid.tmp && mv parent.pid.tmp parent.pid; \
                   printf 'err-before-exit\\n' >&2; \
                   setsid sh -c 'echo $$ > gc.pid.tmp && mv gc.pid.tmp gc.pid && touch ready && exec sleep 10' 2>/dev/null & \
                   while [ ! -f ready ]; do sleep 0.01; done; \
                   exit 0";
        let cancel = CancelToken::new();
        let spec = CommandSpec {
            command: cmd.to_owned(),
            cwd: dir,
            timeout: Some(Duration::from_secs(10)),
            extra_env: BTreeMap::new(),
            owner_user_id: 7,
            task_id: "task-midwait-pipe".into(),
            tool_call_id: "call-midwait-pipe".into(),
            registry: None,
        };
        let cancel_bg = cancel.clone();
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let outcome = execute_command(&spec, &cancel_bg);
            let _ = tx.send(outcome);
        });

        let wait_ready = Instant::now() + Duration::from_secs(5);
        while !ready.is_file() || !parent_pid_file.is_file() {
            assert!(Instant::now() < wait_ready, "grandchild did not start");
            thread::sleep(Duration::from_millis(10));
        }
        let parent_pid: i32 = std::fs::read_to_string(&parent_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while unsafe { libc::kill(parent_pid, 0) } == 0 {
            assert!(Instant::now() < wait_ready, "parent shell did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        // Let `execute_command` enter `collect_pipe_outputs` with `bounded_after_cancel = false`.
        thread::sleep(Duration::from_millis(40));

        let cancel_started = Instant::now();
        assert!(cancel.cancel("planned_restart"));
        let bound = Duration::from_millis(REAP_GRACE_MS * 10);
        let outcome = rx.recv_timeout(bound);
        let elapsed = cancel_started.elapsed();
        drop(cleanup);
        let outcome = match outcome {
            Ok(outcome) => {
                handle.join().unwrap();
                outcome
            }
            Err(_) => {
                handle.join().unwrap();
                panic!(
                    "collect_pipe_outputs blocked past {bound:?} ({elapsed:?}) after mid-wait cancel"
                );
            }
        };
        assert_eq!(outcome.exit_code, Some(0), "{outcome:?}");
        assert!(
            outcome.stderr.contains("err-before-exit"),
            "closed stderr must still be collected: {:?}",
            outcome.stderr
        );
    }

    #[test]
    fn collect_pipe_outputs_direct_mid_wait_cancel_and_grace() {
        use std::sync::mpsc;

        let grace = Duration::from_millis(REAP_GRACE_MS);
        let bound = Duration::from_millis(REAP_GRACE_MS * 10);

        // 1. Mid-wait cancel detaches blocked stdout after REAP_GRACE_MS while keeping closed stderr.
        {
            let wake = Arc::new(ForegroundWake::default());
            let (release_tx, release_rx) = mpsc::channel();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let stdout_handle = thread::spawn(move || {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                let _ = done_tx.send(());
                "late-stdout".to_owned()
            });
            let stderr_wake = Arc::clone(&wake);
            let stderr_handle = thread::spawn(move || {
                stderr_wake.notify_pipe_closed("stderr");
                "stderr-ok".to_owned()
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let canceller = thread::spawn(move || {
                thread::sleep(Duration::from_millis(25));
                let _ = cancel_trigger.cancel("planned_restart");
            });
            let started = Instant::now();
            let (out, err) = collect_pipe_outputs(
                Some(stdout_handle),
                Some(stderr_handle),
                &wake,
                2,
                false,
                &cancel,
                4242,
            );
            let elapsed = started.elapsed();
            canceller.join().unwrap();
            let _ = release_tx.send(());
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(
                elapsed >= grace / 2 && elapsed < bound,
                "mid-wait cancel elapsed {elapsed:?} outside expected range"
            );
            assert_eq!(out, "");
            assert_eq!(err, "stderr-ok");
        }

        // 2. Pipe closing within REAP_GRACE_MS after mid-wait cancel is still collected.
        {
            let wake = Arc::new(ForegroundWake::default());
            let (release_tx, release_rx) = mpsc::channel();
            let stdout_wake = Arc::clone(&wake);
            let stdout_handle = thread::spawn(move || {
                let _ = release_rx.recv();
                stdout_wake.notify_pipe_closed("stdout");
                "stdout-in-grace".to_owned()
            });
            let cancel = CancelToken::new();
            let cancel_trigger = cancel.clone();
            let driver = thread::spawn(move || {
                thread::sleep(Duration::from_millis(20));
                let _ = cancel_trigger.cancel("planned_restart");
                thread::sleep(Duration::from_millis(20));
                let _ = release_tx.send(());
            });
            let (out, err) =
                collect_pipe_outputs(Some(stdout_handle), None, &wake, 1, false, &cancel, 4243);
            driver.join().unwrap();
            assert_eq!(out, "stdout-in-grace");
            assert_eq!(err, "");
        }

        // 3. Without cancel, normal exit waits past REAP_GRACE_MS without truncating.
        {
            let wake = Arc::new(ForegroundWake::default());
            let stdout_wake = Arc::clone(&wake);
            let stdout_handle = thread::spawn(move || {
                thread::sleep(grace + Duration::from_millis(60));
                stdout_wake.notify_pipe_closed("stdout");
                "stdout-after-grace".to_owned()
            });
            let cancel = CancelToken::new();
            let (out, err) =
                collect_pipe_outputs(Some(stdout_handle), None, &wake, 1, false, &cancel, 4244);
            assert_eq!(out, "stdout-after-grace");
            assert_eq!(err, "");
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod stdin_tests {
    use super::*;
    use crate::engine::resident::ActiveTurnRegistration;
    use std::sync::mpsc;

    #[test]
    fn stdin_prompt_covers_queued_bytes_and_never_waits_for_future_output() {
        use std::io::Write;
        let (pipe, mut writer) = std::io::pipe().unwrap();
        let (errors, mut error_writer) = std::io::pipe().unwrap();
        let wake = Arc::new(ForegroundWake::default());
        let mut previews = [None, None];
        let mut reader = prompt_pipe(pipe, &mut previews[0], &wake, true);
        let mut error_reader = prompt_pipe(errors, &mut previews[1], &wake, true);
        // A silent read still requests input while the writer remains open.
        assert_eq!(take_prompt(&previews).as_deref(), Some(""));
        writer.write_all(b"first prompt: ").unwrap();
        error_writer.write_all(b"[yes/no]").unwrap();
        let (before, _) = wake.snapshot_seq();
        // The stdin probe has run before this output drainer gets scheduled.
        assert_eq!(take_prompt(&previews), None);
        let mut buf = [0; 14];
        reader.read_exact(&mut buf).unwrap();
        assert_ne!(wake.snapshot_seq().0, before);
        assert_eq!(&buf, b"first prompt: ");
        assert_eq!(take_prompt(&previews), None);
        writer.write_all(b"next output").unwrap();
        reader.read_exact(&mut [0; 11]).unwrap();
        error_reader.read_exact(&mut [0; 8]).unwrap();
        assert_eq!(
            take_prompt(&previews).as_deref(),
            Some("first prompt: [yes/no]")
        );
        writer.write_all(b"last prompt").unwrap();
        assert_eq!(take_prompt(&previews), None);
        // Losing a drainer must release the foreground wait as well.
        drop(reader);
        assert!(take_prompt(&previews).is_some());
    }

    #[test]
    fn real_command_takes_owned_input_then_eof() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let _turn = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "t".into(),
                conversation_id: "c".into(),
                turn_id: "turn".into(),
                attempt_id: "attempt".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .unwrap();
        let (prompt, prompts) = mpsc::channel();
        let spec = CommandSpec {
            command: "printf 'first prompt: '; IFS= read -r reply; printf 'accepted=<%s>\n' \"$reply\"; printf 'second prompt: '; if ! IFS= read -r more; then printf 'EOF received\n'; fi".into(),
            cwd: std::env::temp_dir(), timeout: Some(Duration::from_secs(10)),
            extra_env: Default::default(), owner_user_id: 7, task_id: "t".into(),
            tool_call_id: "call".into(), registry: Some(Arc::clone(&registry)),
        };
        let child = thread::spawn(move || {
            let _events = spec
                .registry
                .as_ref()
                .unwrap()
                .attach_command_events(
                    "t",
                    "call",
                    "op",
                    Arc::new(move |kind, fields| {
                        prompt.send((kind, fields)).ok()?;
                        let (confirmed, ack) = mpsc::sync_channel(1);
                        confirmed.send(true).ok()?;
                        Some(ack)
                    }),
                )
                .unwrap();
            execute_command(&spec, &cancel)
        });
        let (kind, first) = prompts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(kind, "stdin_request");
        assert!(first["prompt"].as_str().unwrap().contains("first prompt"));
        let first_id = first["stdinId"].as_str().unwrap();
        assert!(!registry.respond_to_command_stdin(8, first_id, Some("foreign")));
        assert!(registry.respond_to_command_stdin(7, first_id, Some("  数据  ")));
        assert!(!registry.respond_to_command_stdin(7, first_id, None));
        let (kind, resolved) = prompts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(kind, "stdin_resolved");
        assert_eq!(resolved["stdinId"], first_id);
        let (kind, second) = prompts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(kind, "stdin_request");
        assert!(second["prompt"].as_str().unwrap().contains("second prompt"));
        let second_id = second["stdinId"].as_str().unwrap();
        assert_ne!(first_id, second_id);
        assert!(registry.respond_to_command_stdin(7, second_id, None));
        let result = child.join().unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("accepted=<  数据  >"));
        assert!(result.stdout.contains("EOF received"));
        assert!(!registry.respond_to_command_stdin(7, second_id, Some("late")));
    }

    #[test]
    fn cancelling_a_live_stdin_request_revokes_the_id() {
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let _turn = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "t".into(),
                conversation_id: "c".into(),
                turn_id: "turn".into(),
                attempt_id: "attempt".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .unwrap();
        let (prompt, prompts) = mpsc::channel();
        let spec = CommandSpec {
            command: "IFS= read -r reply".into(),
            cwd: std::env::temp_dir(),
            timeout: Some(Duration::from_secs(10)),
            extra_env: Default::default(),
            owner_user_id: 7,
            task_id: "t".into(),
            tool_call_id: "call".into(),
            registry: Some(Arc::clone(&registry)),
        };
        let child_cancel = cancel.clone();
        let child = thread::spawn(move || {
            let _events = spec
                .registry
                .as_ref()
                .unwrap()
                .attach_command_events(
                    "t",
                    "call",
                    "op",
                    Arc::new(move |kind, fields| {
                        let (confirmed, ack) = mpsc::sync_channel(1);
                        prompt.send((kind, fields, confirmed)).ok()?;
                        Some(ack)
                    }),
                )
                .unwrap();
            execute_command(&spec, &child_cancel)
        });
        let (kind, request, _pending_publication) =
            prompts.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(kind, "stdin_request");
        assert_eq!(request["prompt"], "");
        cancel.cancel("user_abort");
        let id = request["stdinId"].as_str().unwrap();
        assert!(!registry.respond_to_command_stdin(7, id, Some("too late")));
        let result = child.join().unwrap();
        assert!(result.cancelled);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreground_orphan_sweep_reaps_dead_owner_children_and_skips_live_owner() {
        use std::os::unix::process::CommandExt;

        let dir = std::env::temp_dir().join(format!(
            "tofu-fg-orphan-sweep-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Live owner record must NEVER be reaped or removed.
        let spec = CommandSpec {
            command: "echo ok".into(),
            cwd: dir.clone(),
            timeout: Some(Duration::from_secs(5)),
            extra_env: BTreeMap::new(),
            owner_user_id: 1,
            task_id: "t-live".into(),
            tool_call_id: "call-live".into(),
            registry: None,
        };
        let live_guard = ForegroundCommandRecordGuard::acquire(&dir, &spec, std::process::id())
            .expect("record written");
        assert!(live_guard.path.is_file());
        assert_eq!(sweep_orphaned_foreground_commands(&dir), 0);
        assert!(live_guard.path.is_file());
        drop(live_guard);

        // 2. Orphaned setsid child belonging to a dead owner must be reaped.
        let mut orphan_cmd = Command::new("/bin/sh");
        orphan_cmd
            .arg("-c")
            .arg("sleep 30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            orphan_cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let mut orphan = orphan_cmd.spawn().unwrap();
        let orphan_pid = orphan.id();
        // Wait briefly for setsid to take effect.
        let child_identity = tofu_process_identity::checkpoint_writer::capture_pid(orphan_pid)
            .expect("orphan identity");
        let mut dead_owner = tofu_process_identity::checkpoint_writer::capture().unwrap();
        dead_owner["pid"] = json!(999_999_999u64);
        dead_owner["start_ticks"] = json!(1u64);
        let rec_dir = dir.join(FOREGROUND_COMMAND_DIR);
        std::fs::create_dir_all(&rec_dir).unwrap();
        let orphan_rec = rec_dir.join(format!("999999999_{orphan_pid}_orphan.json"));
        std::fs::write(
            &orphan_rec,
            serde_json::to_vec(&json!({
                "version": 1,
                "pid": orphan_pid,
                "pgid": orphan_pid,
                "ownerPid": 999_999_999u64,
                "ownerIdentity": dead_owner,
                "childIdentity": child_identity,
                "taskId": "t-dead",
                "toolCallId": "call-dead",
                "command": "sleep 30",
                "startedAtMs": 1u64,
            }))
            .unwrap(),
        )
        .unwrap();

        let reaped = sweep_orphaned_foreground_commands(&dir);
        assert_eq!(reaped, 1, "orphaned setsid child must be reaped");
        assert!(!orphan_rec.exists(), "record must be removed after sweep");
        let status = orphan.wait().unwrap();
        assert!(!status.success());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserving_the_requester_foreground_session_releases_only_its_record() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-fg-preserve-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let records = dir.join(FOREGROUND_COMMAND_DIR);
        std::fs::create_dir_all(&records).unwrap();
        let preserved = records.join("1_4242_call-ship.json");
        let other = records.join("1_4343_call-other.json");
        for (path, pid) in [(&preserved, 4242u32), (&other, 4343u32)] {
            std::fs::write(
                path,
                serde_json::to_vec(&json!({"pid": pid, "pgid": pid})).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(release_preserved_foreground_command(&dir, 4242), 1);
        assert!(!preserved.exists(), "the requester's record is released");
        assert!(
            other.exists(),
            "an unrelated foreground record stays for the sweep"
        );
        assert_eq!(release_preserved_foreground_command(&dir, 4242), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn toolchains_cache_reuses_arc_and_invalidates_on_edit() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-tc-cache-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let proj = dir.join("proj");
        let tc_a = dir.join("tc_a");
        let tc_b = dir.join("tc_b");
        std::fs::create_dir_all(&proj).unwrap();
        let manifest = proj.join("tofu.toolchains.json");
        std::fs::write(
            &manifest,
            json!({
                "version": 1,
                "toolchains": {
                    "alpha": {
                        "location": tc_a.to_str().unwrap(),
                        "path": ["bin"],
                        "env": {"ALPHA_VER": "1"},
                        "provides": ["alpha-bin"],
                        "install": "true"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();

        let tmp_roots = vec![dir.join("forbidden_tmp").to_string_lossy().into_owned()];

        // 1. Cold parse caches an Arc; second call returns the exact same Arc pointer.
        let first = cached_toolchain_registry(&proj, &tmp_roots)
            .unwrap()
            .expect("cached manifest");
        let second = cached_toolchain_registry(&proj, &tmp_roots)
            .unwrap()
            .expect("cached hit");
        assert!(
            Arc::ptr_eq(&first, &second),
            "unchanged manifest should hit in-process cache"
        );

        // 2. Dynamic directory existence is re-checked without invalidating manifest cache.
        let mut env1 = BTreeMap::new();
        let missing1 =
            apply_project_toolchains_with_tmp_roots(&proj, &mut env1, &tmp_roots).unwrap();
        assert_eq!(missing1.as_deref(), Some("alpha"));
        assert!(!env1.contains_key("ALPHA_VER"));

        std::fs::create_dir_all(tc_a.join("bin")).unwrap();
        let mut env2 = BTreeMap::new();
        let missing2 =
            apply_project_toolchains_with_tmp_roots(&proj, &mut env2, &tmp_roots).unwrap();
        assert_eq!(missing2, None);
        assert_eq!(env2.get("ALPHA_VER").map(String::as_str), Some("1"));

        // 3. Editing tofu.toolchains.json invalidates the witness immediately.
        std::fs::create_dir_all(tc_b.join("bin")).unwrap();
        std::fs::write(
            &manifest,
            json!({
                "version": 1,
                "toolchains": {
                    "beta": {
                        "location": tc_b.to_str().unwrap(),
                        "path": ["bin"],
                        "env": {"BETA_VER": "22"},
                        "provides": ["beta-bin"],
                        "install": "true"
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        let third = cached_toolchain_registry(&proj, &tmp_roots)
            .unwrap()
            .expect("invalidated manifest");
        assert!(
            !Arc::ptr_eq(&first, &third),
            "modified manifest must invalidate cached Arc"
        );
        let mut env3 = BTreeMap::new();
        let missing3 =
            apply_project_toolchains_with_tmp_roots(&proj, &mut env3, &tmp_roots).unwrap();
        assert_eq!(missing3, None);
        assert_eq!(env3.get("BETA_VER").map(String::as_str), Some("22"));
        assert!(!env3.contains_key("ALPHA_VER"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_outcome_distinguishes_user_interrupt_from_turn_cancel() {
        let interrupted_outcome = CommandOutcome {
            exit_code: None,
            signal: Some(15),
            timed_out: false,
            cancelled: false,
            interrupted: true,
            backgrounded: false,
            background_command_id: None,
            error_kind: Some("interrupted".to_owned()),
            stdout: "partial-before-interrupt\n".into(),
            stderr: String::new(),
            pid: Some(42),
        };
        assert!(interrupted_outcome.is_error());
        let interrupted_text = interrupted_outcome.format_tool_output("sleep 30");
        assert!(
            interrupted_text.contains("partial-before-interrupt"),
            "{interrupted_text}"
        );
        assert!(
            interrupted_text.contains("[Command interrupted by user]"),
            "user interrupt must emit [Command interrupted by user], got: {interrupted_text}"
        );
        assert!(
            !interrupted_text.contains("[Command cancelled]"),
            "user interrupt must not emit [Command cancelled], got: {interrupted_text}"
        );

        let cancelled_outcome = CommandOutcome {
            exit_code: None,
            signal: Some(15),
            timed_out: false,
            cancelled: true,
            interrupted: false,
            backgrounded: false,
            background_command_id: None,
            error_kind: Some("cancelled".to_owned()),
            stdout: "partial-before-cancel\n".into(),
            stderr: String::new(),
            pid: Some(43),
        };
        assert!(cancelled_outcome.is_error());
        let cancelled_text = cancelled_outcome.format_tool_output("sleep 30");
        assert!(
            cancelled_text.contains("[Command cancelled]"),
            "whole-turn cancel must emit [Command cancelled], got: {cancelled_text}"
        );
        assert!(
            !cancelled_text.contains("[Command interrupted by user]"),
            "whole-turn cancel must not emit [Command interrupted by user], got: {cancelled_text}"
        );

        // Verify tofu-tasks display classifies both consistently as interrupted.
        let disp_interrupted = tofu_tasks::tool_display::format_tool_result(
            "run_command",
            &json!({"command": "sleep 30"}),
            &interrupted_text,
            true,
        );
        let meta_interrupted = &disp_interrupted.results.expect("command meta")[0];
        assert_eq!(meta_interrupted["interrupted"], json!(true));
        assert_eq!(meta_interrupted["badge"], json!("interrupted"));

        let disp_cancelled = tofu_tasks::tool_display::format_tool_result(
            "run_command",
            &json!({"command": "sleep 30"}),
            &cancelled_text,
            true,
        );
        let meta_cancelled = &disp_cancelled.results.expect("command meta")[0];
        assert_eq!(meta_cancelled["interrupted"], json!(true));
        assert_eq!(meta_cancelled["badge"], json!("interrupted"));
    }

    #[cfg(unix)]
    #[test]
    fn foreground_interrupt_sets_interrupted_without_cancelling_turn() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-fg-interrupt-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let ready = dir.join("ready");
        let registry = ActiveTurnRegistry::new();
        let cancel = CancelToken::new();
        let _turn = registry
            .register(ActiveTurnRegistration {
                owner_user_id: 7,
                task_id: "task-intr".into(),
                conversation_id: "conv-intr".into(),
                turn_id: "turn-intr".into(),
                attempt_id: "attempt-intr".into(),
                status: "running".into(),
                cancel: cancel.clone(),
                pid: None,
            })
            .unwrap();

        let dir_clone = dir.clone();
        let registry_clone = Arc::clone(&registry);
        let cancel_clone = cancel.clone();
        let handle = thread::spawn(move || {
            tool_run_command(
                &dir_clone,
                7,
                "task-intr",
                "call-intr",
                Some(registry_clone),
                Some(Duration::from_secs(10)),
                None,
                None,
                Duration::from_secs(1),
                &json!({
                    "command": "printf 'partial-before-interrupt\\n'; touch ready; sleep 30"
                }),
                &cancel_clone,
            )
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        // The shell can run before its parent has registered the interrupt
        // token. Require both the partial output and an interruptible slot.
        while !ready.is_file() || !registry.task_has_live_commands("task-intr") {
            assert!(Instant::now() < deadline, "command did not become ready");
            thread::sleep(Duration::from_millis(10));
        }
        let reply = registry
            .interrupt_owned(7, "task-intr", "user_interrupt")
            .expect("registered task");
        assert_eq!(reply["interrupted"], json!(true), "{reply}");
        let run = handle.join().unwrap();
        assert!(
            !cancel.is_cancelled(),
            "foreground interrupt must not cancel the whole turn"
        );
        let ToolRun::Finished { output, is_error } = run else {
            panic!("expected Finished after foreground interrupt, got {run:?}");
        };
        assert!(is_error);
        assert!(output.contains("partial-before-interrupt"), "{output}");
        assert!(output.contains("[Command interrupted by user]"), "{output}");
        assert!(!output.contains("[Command cancelled]"), "{output}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn wait_after_sigkill_returns_timed_out_bounded_by_reap_grace() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;

        let stop = Arc::new(AtomicBool::new(false));
        let polls = Arc::new(AtomicUsize::new(0));
        let stop_bg = Arc::clone(&stop);
        let polls_bg = Arc::clone(&polls);
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        let handle = thread::spawn(move || {
            let res: std::io::Result<()> = wait_after_sigkill(|| {
                polls_bg.fetch_add(1, Ordering::Relaxed);
                if stop_bg.load(Ordering::Relaxed) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "test watchdog aborted unbounded wait",
                    ));
                }
                Ok(None)
            });
            let _ = tx.send((res, started.elapsed()));
        });

        let watchdog = Duration::from_millis(REAP_GRACE_MS * 10);
        let outcome = rx.recv_timeout(watchdog);
        stop.store(true, Ordering::Relaxed);
        handle.join().expect("waiter helper thread should exit");

        let (res, elapsed) = outcome.expect("wait_after_sigkill must not hang past REAP_GRACE_MS");
        let err = res.expect_err("expected TimedOut when try_wait keeps returning Ok(None)");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            elapsed >= Duration::from_millis(REAP_GRACE_MS),
            "returned before REAP_GRACE_MS elapsed: {elapsed:?}"
        );
        assert!(
            polls.load(Ordering::Relaxed) >= 2,
            "expected multiple poll attempts within grace window"
        );
    }

    #[cfg(unix)]
    #[test]
    fn wait_after_sigkill_returns_status_and_propagates_errors() {
        let mut attempts = 0_usize;
        let status = wait_after_sigkill(|| {
            attempts += 1;
            if attempts == 3 {
                Ok(Some(42_u8))
            } else {
                Ok(None)
            }
        })
        .expect("should return status when child exits within grace");
        assert_eq!(status, 42);
        assert_eq!(attempts, 3);

        let err: std::io::Error = wait_after_sigkill::<()>(|| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "boom",
            ))
        })
        .expect_err("should propagate non-timeout try_wait errors");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }
}

#[cfg(test)]
mod w30_changed_json_tests {
    use super::*;

    #[test]
    fn w30_validate_changed_json_file_rejects_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let valid = dir.path().join("ok.json");
        std::fs::write(&valid, r#"{"ok":true}"#).unwrap();
        validate_changed_json_file(&valid, "ok.json").expect("valid JSON passes");

        let invalid = dir.path().join("bad.json");
        std::fs::write(&invalid, r#"{"ok":}"#).unwrap();
        validate_changed_json_file(&invalid, "bad.json").expect_err("invalid JSON fails");

        let max_bytes = tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
        let big = dir.path().join("big.json");
        let mut payload = vec![b' '; max_bytes + 1];
        payload[0] = b'{';
        payload[max_bytes] = b'}';
        std::fs::write(&big, &payload).unwrap();
        let err = validate_changed_json_file(&big, "big.json")
            .expect_err("JSON exceeding MAX_FRAME_BODY_BYTES must fail");
        assert!(
            err.to_string().contains("exceeds maximum size"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn w30_validate_changed_json_file_rejects_symlink_and_fifo() {
        use std::os::unix::fs::{symlink, OpenOptionsExt};

        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target.json");
        std::fs::write(&target, r#"{"ok":true}"#).unwrap();
        let link = dir.path().join("link.json");
        symlink(&target, &link).unwrap();
        let err =
            validate_changed_json_file(&link, "link.json").expect_err("symlinked JSON must fail");
        assert!(
            err.to_string().contains("symlink"),
            "unexpected error: {err}"
        );

        let fifo = dir.path().join("pipe.json");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed: {status:?}");
        let fifo_clone = fifo.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = tx.send(validate_changed_json_file(&fifo_clone, "pipe.json"));
        });
        let res = match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(r) => {
                handle.join().unwrap();
                r
            }
            Err(_) => {
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&fifo);
                let _ = handle.join();
                panic!("validate_changed_json_file blocked on FIFO");
            }
        };
        let err = res.expect_err("FIFO JSON must fail");
        assert!(
            err.to_string().contains("regular file"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn execute_command_supports_bash_pipefail_and_pipestatus_when_bash_present() {
        if !Path::new("/bin/bash").is_file() && !Path::new("/usr/bin/bash").is_file() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let spec = CommandSpec {
            command: "set -euo pipefail; printf 'ok\\n' | cat; echo status=${PIPESTATUS[0]}".into(),
            cwd: dir.path().to_path_buf(),
            timeout: Some(Duration::from_secs(10)),
            extra_env: BTreeMap::new(),
            owner_user_id: 0,
            task_id: String::new(),
            tool_call_id: String::new(),
            registry: None,
        };
        let out = execute_command(&spec, &CancelToken::new());
        assert!(
            !out.is_error(),
            "bash pipefail/PIPESTATUS command must succeed, got: {out:?}"
        );
        assert!(out.stdout.contains("status=0"), "stdout={}", out.stdout);
    }
}
