use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::inspect::{
    build_frontend_stage, git_changed_files_since, git_head, hash_files_dedup, measure_frontend_at,
    project_status, read_regular_nofollow_to_string_bounded, running_storage_sha, sha256_bytes,
    short_hash, target_dir, LIVE_DIGEST_TIMEOUT,
};
use super::planner::ShipPlan;
use super::probe::{http_get_json, http_request, tail_lines};

// ── Production Smart Ship (`tofu-xtask ship`) ───────────────────────────────

pub(super) fn ship_usage() -> &'static str {
    "Usage: tofu-xtask ship [--plan] [--full] [--frontend-only] [--skip-frontend] [--probe SPEC]... [--verify-cmd CMD]... [--no-rollback] [--allow-rollback] [--port N] [--supervisor-port N] [--json]\n\
     \n\
     Computes the exact minimal build set from the Cargo dependency graph vs the live server,\n\
     reuses untouched verified binaries, performs zero-downtime frontend refreshes when no Rust\n\
     runtime crate changed, restarts safely with persistent scratch, runs smoke + custom probes\n\
     post-restart (auto-rolling back on failure), refuses stale ancestor rollbacks unless\n\
     --allow-rollback is explicitly supplied, and emits a structured verdict."
}

pub(super) fn create_ship_scratch(root: &Path) -> Result<PathBuf, String> {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let dir = root
        .join("data/scratch/ship")
        .join(format!("{ts}-{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| format!("create ship scratch {}: {e}", dir.display()))?;
    Ok(dir)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ByteBindingProof {
    pub(super) verified: bool,
    pub(super) literals_checked: u64,
    pub(super) verification_scope: String,
}

pub(super) fn build_verify_plan_json(
    server_bin: &Path,
    server_sha: &str,
    engine_bin: &Path,
    engine_sha: &str,
    sql_bin: &Path,
    tofu_db_bin: Option<&Path>,
    manager_bin: Option<&Path>,
) -> Value {
    let multicall_engine = !server_sha.is_empty() && server_sha == engine_sha;
    let mut command_argv = vec![
        "cargo",
        "build",
        "--release",
        "--locked",
        "--offline",
        "-p",
        "tofu-server",
        "--bin",
        "tofu-server",
    ];
    if !multicall_engine {
        command_argv.extend(["-p", "tofu-core-rs", "--bin", "tofu-engine"]);
    }
    command_argv.extend(["-p", "tofu-sql-authority", "--bin", "tofu-sql-authority"]);
    if tofu_db_bin.is_some() {
        command_argv.extend(["-p", "tofu-db", "--bin", "tofu-db"]);
    }
    if manager_bin.is_some() {
        command_argv.extend(["-p", "tofu-manager", "--bin", "tofu-manager"]);
    }
    let mut artifacts = vec![
        json!({"role": "server", "path": server_bin.to_string_lossy(), "kind": "file"}),
        json!({"role": "engine", "path": engine_bin.to_string_lossy(), "kind": "file"}),
        json!({"role": "sql-authority", "path": sql_bin.to_string_lossy(), "kind": "file"}),
    ];
    if let Some(db) = tofu_db_bin {
        artifacts.push(json!({"role": "tofu-db", "path": db.to_string_lossy(), "kind": "file"}));
    }
    if let Some(mgr) = manager_bin {
        artifacts.push(json!({"role": "manager", "path": mgr.to_string_lossy(), "kind": "file"}));
    }
    let multicall_links = if multicall_engine {
        vec![json!({
            "source": server_bin.to_string_lossy(),
            "target": engine_bin.to_string_lossy(),
        })]
    } else {
        Vec::new()
    };
    json!({
        "schema": "tofu.build-plan/v1",
        "profile": "release",
        "locked": true,
        "offline": true,
        "commandArgv": command_argv,
        "multicallLinks": multicall_links,
        "artifacts": artifacts,
    })
}

pub(super) fn verify_release_bytes(
    root: &Path,
    verify_script: &Path,
    revision: &str,
    verify_plan: &Value,
    scratch: &Path,
) -> Result<ByteBindingProof, String> {
    if !verify_script.is_file() {
        return Err(format!(
            "byte-binding verifier missing at {}; refusing to publish unverified binaries",
            verify_script.display()
        ));
    }
    let plan_str = verify_plan.to_string();
    let out = Command::new("node")
        .arg(verify_script)
        .args([
            "verify",
            "--project",
            &root.to_string_lossy(),
            "--plan-json",
            &plan_str,
            "--revision",
            revision,
        ])
        .current_dir(root)
        .env("TMPDIR", scratch)
        .output()
        .map_err(|e| format!("spawn {}: {e}", verify_script.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let parsed: Value = serde_json::from_str(&stdout).map_err(|e| {
        format!(
            "release_build_verify.cjs exited {:?} with non-JSON output ({e}):\n{}",
            out.status.code(),
            tail_lines(&format!("{stdout}\n{stderr}"), 20)
        )
    })?;
    let verified = parsed.get("verified").and_then(Value::as_bool) == Some(true);
    let workspace_present = parsed.get("workspacePresent").and_then(Value::as_bool) == Some(true);
    let binaries = parsed
        .get("binaries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let literals_checked: u64 = binaries
        .iter()
        .map(|b| {
            b.get("literals")
                .and_then(Value::as_array)
                .map(|arr| arr.len() as u64)
                .unwrap_or(0)
        })
        .sum();
    let verification_scope = binaries
        .first()
        .and_then(|b| b.get("literalScope"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("own")
        .to_owned();

    if !out.status.success() || !verified {
        let failure_summary = parsed
            .get("failures")
            .and_then(Value::as_array)
            .filter(|arr| !arr.is_empty())
            .map(|arr| {
                arr.iter()
                    .map(|f| {
                        let role = f.get("role").and_then(Value::as_str).unwrap_or("?");
                        let reason = f.get("reason").and_then(Value::as_str).unwrap_or("unknown");
                        let detail = f.get("detail").and_then(Value::as_str).unwrap_or("");
                        format!("{role} ({reason}): {detail}")
                    })
                    .collect::<Vec<_>>()
                    .join(" | ")
            })
            .unwrap_or_else(|| tail_lines(&format!("{stdout}\n{stderr}"), 10));
        return Err(format!(
            "build-literals-unverified (exit {:?}): {failure_summary}",
            out.status.code()
        ));
    }
    if workspace_present && literals_checked == 0 {
        return Err(
            "build-literals-unverified: verifier checked 0 literals despite workspace sources being present"
                .to_owned(),
        );
    }

    Ok(ByteBindingProof {
        verified: true,
        literals_checked,
        verification_scope,
    })
}

pub(super) fn build_provenance_json_with_digests(
    head_at_start: &str,
    head_at_finish: &str,
    cargo_args: &[String],
    file_artifacts: &[(&str, &Path, &str, u64)],
    frontend_info: &Value,
    binding: &ByteBindingProof,
) -> Value {
    let mut artifacts: Vec<Value> = file_artifacts
        .iter()
        .map(|(role, path, sha, size)| {
            json!({
                "role": role,
                "path": path.to_string_lossy(),
                "kind": "file",
                "sha256": sha,
                "size": size,
            })
        })
        .collect();

    let manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tree_sha = frontend_info
        .get("treeSha256")
        .and_then(Value::as_str)
        .unwrap_or("");
    let files = frontend_info
        .get("files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let entries = frontend_info
        .get("entries")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let bytes = frontend_info
        .get("bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let entry_chunk = frontend_info
        .get("entryChunk")
        .and_then(Value::as_str)
        .unwrap_or("");

    artifacts.push(json!({
        "role": "frontend",
        "path": "static/vite",
        "kind": "tree",
        "source": "checkout",
        "sha256": tree_sha,
        "size": bytes,
        "manifestSha256": manifest_sha,
        "files": files,
        "entries": entries,
        "entryChunk": entry_chunk,
    }));

    let command_str = if cargo_args.is_empty() {
        "tofu-xtask ship (reused verified binaries)".to_owned()
    } else {
        let mut command = vec!["cargo".to_owned()];
        command.extend_from_slice(cargo_args);
        command.join(" ")
    };

    json!({
        "provider": "tofu-xtask-ship",
        "command": command_str,
        "locked": true,
        "offline": true,
        "profile": "release",
        "sourceRevision": head_at_start,
        "headAtStart": head_at_start,
        "headAtFinish": head_at_finish,
        "sourceMovedDuringBuild": head_at_start != head_at_finish,
        "verified": binding.verified,
        "literalsChecked": binding.literals_checked,
        "verificationScope": binding.verification_scope,
        "reused": false,
        "artifacts": artifacts,
        "frontend": {
            "source": "checkout",
            "path": "static/vite",
            "manifestPath": "static/vite/manifest.json",
            "manifestSha256": manifest_sha,
            "treeSha256": tree_sha,
            "files": files,
            "entries": entries,
            "entryChunk": entry_chunk,
        },
    })
}

#[cfg(test)]
pub(super) fn build_provenance_json(
    head_at_start: &str,
    head_at_finish: &str,
    cargo_args: &[String],
    server_bin: &Path,
    engine_bin: &Path,
    sql_bin: &Path,
    tofu_db_bin: Option<&Path>,
    manager_bin: Option<&Path>,
    frontend_info: &Value,
    binding: &ByteBindingProof,
) -> Result<Value, String> {
    let mut entries: Vec<(&str, &Path)> = vec![
        ("server", server_bin),
        ("engine", engine_bin),
        ("sql-authority", sql_bin),
    ];
    if let Some(db) = tofu_db_bin {
        entries.push(("tofu-db", db));
    }
    if let Some(mgr) = manager_bin {
        entries.push(("manager", mgr));
    }
    let paths: Vec<&Path> = entries.iter().map(|(_, path)| *path).collect();
    let digests = hash_files_dedup(&paths)?;
    let file_artifacts: Vec<(&str, &Path, &str, u64)> = entries
        .iter()
        .zip(digests.iter())
        .map(|((role, path), (sha, size))| (*role, *path, sha.as_str(), *size))
        .collect();
    Ok(build_provenance_json_with_digests(
        head_at_start,
        head_at_finish,
        cargo_args,
        &file_artifacts,
        frontend_info,
        binding,
    ))
}

/// Matches `tofu-manager/src/resident.rs` readiness poll cadence.
const LIVE_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(50);

pub(super) fn poll_live_digest(
    server_url: &str,
    expected_sha: &str,
    must_differ_from_boot_id: Option<&str>,
) -> Result<(u32, String), String> {
    let deadline = Instant::now() + LIVE_DIGEST_TIMEOUT;
    let mut last_seen = String::new();
    while Instant::now() < deadline {
        if let Ok((200, health)) = http_get_json(server_url, "/api/health") {
            let digest = health
                .pointer("/codeFingerprint/digest")
                .and_then(Value::as_str)
                .unwrap_or("");
            last_seen = digest.to_owned();
            if digest == expected_sha {
                let pid = health.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                let boot_id = health
                    .get("bootId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let boot_ok = match must_differ_from_boot_id {
                    Some(prev) if !prev.is_empty() => !boot_id.is_empty() && boot_id != prev,
                    _ => true,
                };
                if boot_ok {
                    return Ok((pid, boot_id));
                }
            }
        }
        thread::sleep(LIVE_READINESS_POLL_INTERVAL);
    }
    Err(format!(
        "server at {server_url} did not report digest {} within {}s (last seen: {})",
        short_hash(expected_sha),
        LIVE_DIGEST_TIMEOUT.as_secs(),
        if last_seen.is_empty() {
            "none"
        } else {
            short_hash(&last_seen)
        }
    ))
}

pub(super) fn measure_live_manifest_sha(server_url: &str) -> Result<String, String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(resp) = http_request(server_url, "GET", "/static/vite/manifest.json") {
            if resp.status == 200 && !resp.body.is_empty() {
                return Ok(sha256_bytes(&resp.body));
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(LIVE_READINESS_POLL_INTERVAL);
    }
    Err(format!(
        "could not read non-empty 200 /static/vite/manifest.json from {server_url}"
    ))
}

pub(super) fn run_script_checked(
    root: &Path,
    script: &Path,
    args: &[String],
    envs: &[(&str, &str)],
    scratch: &Path,
) -> Result<String, String> {
    let mut cmd = Command::new(script);
    cmd.args(args).current_dir(root).env("TMPDIR", scratch);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("spawn {}: {e}", script.display()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if !out.status.success() {
        return Err(format!(
            "{} exited {:?}:\n{}",
            script
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("script"),
            out.status.code(),
            tail_lines(&format!("{stdout}\n{stderr}"), 20)
        ));
    }
    Ok(stdout)
}

pub(super) fn prune_old_releases(root: &Path) {
    let releases = root.join("data/releases");
    let Ok(current) = fs::canonicalize(releases.join("current")) else {
        return;
    };
    let Ok(entries) = fs::read_dir(&releases) else {
        return;
    };
    let mut slots: Vec<(PathBuf, SystemTime)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let path = entry.path();
                if path.is_dir() {
                    let mtime = entry
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(UNIX_EPOCH);
                    return Some((path, mtime));
                }
            }
            None
        })
        .collect();
    slots.sort_by_key(|a| std::cmp::Reverse(a.1));
    let mut keep = BTreeSet::new();
    keep.insert(current);
    for (path, _) in slots.iter().take(3) {
        if let Ok(real) = fs::canonicalize(path) {
            keep.insert(real);
        }
    }
    for (path, _) in slots {
        if let Ok(real) = fs::canonicalize(&path) {
            if !keep.contains(&real) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
    prune_stale_release_backups(&target_dir(root).join("ship/release"));
}

/// Reclaim stale `*.bak-*` backup copies (e.g. `tofu-db.bak-YYYYMMDD`) in
/// `target/release/` that are not mapped by any live process executable.
/// Strictly `ResourceClass::Retention` hygiene cleanup; never removes active
/// binaries or live `/proc/*/exe` targets.
pub(super) fn prune_stale_release_backups(release_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(release_dir) else {
        return 0;
    };
    let mut live_exes = BTreeSet::new();
    #[cfg(target_os = "linux")]
    if let Ok(procs) = fs::read_dir("/proc") {
        for proc_entry in procs.flatten() {
            let name = proc_entry.file_name();
            if name
                .to_str()
                .is_some_and(|s| s.bytes().all(|b| b.is_ascii_digit()))
            {
                if let Ok(exe) = fs::read_link(proc_entry.path().join("exe")) {
                    live_exes.insert(fs::canonicalize(&exe).unwrap_or(exe));
                }
            }
        }
    }
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.contains(".bak-") {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.file_type().is_file() {
            continue;
        }
        let canon = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if live_exes.contains(&canon) {
            continue;
        }
        if fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct FrontendAssetPruneReport {
    pub(super) removed_files: usize,
    pub(super) removed_bytes: u64,
    pub(super) kept_files: usize,
}

fn normalize_manifest_rel_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let stripped = normalized.trim_start_matches('/');
    if stripped.is_empty() || stripped.split('/').any(|seg| seg.is_empty() || seg == "..") {
        return None;
    }
    Some(stripped.to_owned())
}

fn collect_manifest_referenced_paths(manifest_path: &Path) -> Result<BTreeSet<String>, String> {
    let text = read_regular_nofollow_to_string_bounded(
        manifest_path,
        crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64,
    )
    .map_err(|e| format!("read {}: {e}", manifest_path.display()))?;
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|e| format!("parse {}: {e}", manifest_path.display()))?;
    let Some(obj) = parsed.as_object() else {
        return Err(format!("{} is not a JSON object", manifest_path.display()));
    };
    let mut files = BTreeSet::new();
    for entry in obj.values() {
        let Some(entry_obj) = entry.as_object() else {
            continue;
        };
        if let Some(file) = entry_obj
            .get("file")
            .and_then(Value::as_str)
            .and_then(normalize_manifest_rel_path)
        {
            files.insert(file);
        }
        for key in ["css", "assets"] {
            if let Some(arr) = entry_obj.get(key).and_then(Value::as_array) {
                for item in arr {
                    if let Some(rel) = item.as_str().and_then(normalize_manifest_rel_path) {
                        files.insert(rel);
                    }
                }
            }
        }
    }
    Ok(files)
}

fn walk_asset_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            walk_asset_files(&path, out);
        } else if meta.file_type().is_file() {
            out.push(path);
        }
    }
}

/// Remove unreferenced stale hashed assets under `static/vite/assets/` after a
/// frontend publication, while strictly preserving every asset referenced by
/// EITHER `static/vite/manifest.json` OR `static/vite/previous-manifest.json`
/// (zero-downtime rolling window) and any in-flight `.publish-*` temporary files.
///
/// Fails closed (removes 0 files) if `manifest.json` is missing/empty/malformed
/// or if an existing `previous-manifest.json` cannot be parsed.
pub(super) fn prune_stale_frontend_assets(root: &Path) -> FrontendAssetPruneReport {
    let vite_dir = root.join("static/vite");
    let assets_dir = vite_dir.join("assets");
    if !assets_dir.is_dir() {
        return FrontendAssetPruneReport::default();
    }

    let primary_path = vite_dir.join("manifest.json");
    let Ok(mut keep) = collect_manifest_referenced_paths(&primary_path) else {
        return FrontendAssetPruneReport::default();
    };
    if keep.is_empty() {
        return FrontendAssetPruneReport::default();
    }

    let previous_path = vite_dir.join("previous-manifest.json");
    if previous_path.exists() {
        let Ok(prev_refs) = collect_manifest_referenced_paths(&previous_path) else {
            return FrontendAssetPruneReport::default();
        };
        keep.extend(prev_refs);
    }

    let mut files = Vec::new();
    walk_asset_files(&assets_dir, &mut files);
    let mut report = FrontendAssetPruneReport::default();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.contains(".publish-") {
            report.kept_files += 1;
            continue;
        }
        let Ok(rel) = file.strip_prefix(&vite_dir) else {
            report.kept_files += 1;
            continue;
        };
        let rel_posix = rel.to_string_lossy().replace('\\', "/");
        if keep.contains(&rel_posix) {
            report.kept_files += 1;
            continue;
        }
        let size = fs::symlink_metadata(&file).map(|m| m.len()).unwrap_or(0);
        if fs::remove_file(&file).is_ok() {
            report.removed_files += 1;
            report.removed_bytes = report.removed_bytes.saturating_add(size);
        } else {
            report.kept_files += 1;
        }
    }
    report
}

pub(super) const FRONTEND_REL_PATH: &str = "static/vite";
pub(super) const PREV_FRONTEND_SNAPSHOT_NAME: &str = "prev-frontend";
pub(super) const RELEASE_FRONTEND_DIR_NAME: &str = "frontend";

pub(super) fn frontend_snapshot_path(scratch: &Path) -> PathBuf {
    scratch.join(PREV_FRONTEND_SNAPSHOT_NAME)
}

fn remove_path_if_exists(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_dir() {
                fs::remove_dir_all(path)
                    .map_err(|e| format!("remove dir {}: {e}", path.display()))?;
            } else {
                fs::remove_file(path)
                    .map_err(|e| format!("remove file {}: {e}", path.display()))?;
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("stat {}: {err}", path.display())),
    }
}

fn is_too_many_links(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(31) // EMLINK
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn copy_tree_recursive<F>(
    src: &Path,
    dst: &Path,
    link_file: &mut F,
    try_hardlink: &mut bool,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let src_meta = fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() {
        return Err(format!("refusing to copy symlink {}", src.display()));
    }
    if !src_meta.is_dir() {
        return Err(format!("expected directory at {}", src.display()));
    }
    fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read entry in {}: {e}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("stat {}: {e}", src_path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!("refusing to copy symlink {}", src_path.display()));
        }
        if ft.is_dir() {
            copy_tree_recursive(&src_path, &dst_path, link_file, try_hardlink)?;
        } else if ft.is_file() {
            if *try_hardlink {
                match link_file(&src_path, &dst_path) {
                    Ok(()) => continue,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::CrossesDevices | io::ErrorKind::Unsupported
                        ) =>
                    {
                        *try_hardlink = false;
                    }
                    Err(err) if is_too_many_links(&err) => {}
                    Err(err) => {
                        return Err(format!(
                            "hardlink {} -> {}: {err}",
                            src_path.display(),
                            dst_path.display()
                        ));
                    }
                }
            }
            fs::copy(&src_path, &dst_path).map_err(|e| {
                format!("copy {} -> {}: {e}", src_path.display(), dst_path.display())
            })?;
        } else {
            return Err(format!(
                "refusing to copy non-regular file {}",
                src_path.display()
            ));
        }
    }
    Ok(())
}

/// Recursively copy `src` into `dst` using `link_file` first, falling back to
/// `fs::copy` on cross-device (`EXDEV`), unsupported, or per-file `EMLINK`
/// failures. Symlinks and non-regular entries are refused fail-closed.
pub(super) fn copy_tree_hardlink_or_copy_with<F>(
    src: &Path,
    dst: &Path,
    mut link_file: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let mut try_hardlink = true;
    copy_tree_recursive(src, dst, &mut link_file, &mut try_hardlink)
}

pub(super) fn copy_tree_hardlink_or_copy(src: &Path, dst: &Path) -> Result<(), String> {
    copy_tree_hardlink_or_copy_with(src, dst, |from, to| fs::hard_link(from, to))
}

fn format_sibling_name(name: &OsStr, suffix: &str, pid: u32) -> OsString {
    let mut out = OsString::from(".");
    out.push(name);
    out.push(format!("-{suffix}-{pid}"));
    out
}

/// Exercise the portable rollback path, even where Linux supports exchange.
#[cfg(test)]
pub(super) fn replace_dir_atomically_with_rename<F>(
    src: &Path,
    dst: &Path,
    rename_fn: F,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    replace_directory(src, dst, rename_fn, false)
}

fn replace_directory<F>(
    src: &Path,
    dst: &Path,
    mut rename_fn: F,
    exchange: bool,
) -> Result<(), String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    let src_meta = fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() {
        return Err(format!("refusing to copy symlink {}", src.display()));
    }
    if !src_meta.is_dir() {
        return Err(format!("expected directory at {}", src.display()));
    }
    let parent = dst
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| format!("target {} has no parent directory", dst.display()))?;
    let name = dst
        .file_name()
        .ok_or_else(|| format!("target {} has no file name", dst.display()))?;
    fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;

    let pid = std::process::id();
    let staging = parent.join(format_sibling_name(name, "restore", pid));
    let backup = parent.join(format_sibling_name(name, "old", pid));
    remove_path_if_exists(&staging)?;
    remove_path_if_exists(&backup)?;

    if let Err(err) = copy_tree_hardlink_or_copy(src, &staging) {
        let _ = remove_path_if_exists(&staging);
        return Err(err);
    }

    match fs::symlink_metadata(dst) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                let _ = remove_path_if_exists(&staging);
                return Err(format!("refusing to replace symlink {}", dst.display()));
            }
            if !meta.is_dir() {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "refusing to replace non-directory {}",
                    dst.display()
                ));
            }
            if exchange {
                #[cfg(target_os = "linux")]
                {
                    use rustix::fs::{renameat_with, RenameFlags, CWD};
                    // Both entries exist. Swap them with a single syscall so
                    // a reader never sees an absent manifest between renames.
                    let result = renameat_with(CWD, &staging, CWD, dst, RenameFlags::EXCHANGE);
                    if let Err(e) = fs::remove_dir_all(&staging) {
                        eprintln!(
                            "[ship] warning: remove {} after exchange: {e}",
                            staging.display()
                        );
                    }
                    return result.map_err(|e| {
                        format!("exchange {} and {}: {e}", staging.display(), dst.display())
                    });
                }
            }
            if let Err(err) = rename_fn(dst, &backup) {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "move existing {} -> {}: {err}",
                    dst.display(),
                    backup.display()
                ));
            }
            if let Err(err) = rename_fn(&staging, dst) {
                let rollback_note = match rename_fn(&backup, dst) {
                    Ok(()) => String::new(),
                    Err(rb) => format!(
                        " (rollback {} -> {} also failed: {rb})",
                        backup.display(),
                        dst.display()
                    ),
                };
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "install {} -> {}: {err}{rollback_note}",
                    staging.display(),
                    dst.display()
                ));
            }
            if let Err(err) = fs::remove_dir_all(&backup) {
                eprintln!(
                    "[ship] warning: failed to remove swapped backup {}: {err}",
                    backup.display()
                );
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if let Err(rename_err) = rename_fn(&staging, dst) {
                let _ = remove_path_if_exists(&staging);
                return Err(format!(
                    "install {} -> {}: {rename_err}",
                    staging.display(),
                    dst.display()
                ));
            }
        }
        Err(err) => {
            let _ = remove_path_if_exists(&staging);
            return Err(format!("stat {}: {err}", dst.display()));
        }
    }
    Ok(())
}

pub(super) fn replace_dir_atomically(src: &Path, dst: &Path) -> Result<(), String> {
    replace_directory(
        src,
        dst,
        |from, to| fs::rename(from, to),
        cfg!(target_os = "linux"),
    )
}

/// Snapshot `root/static/vite` into `scratch/prev-frontend` before a frontend
/// build overwrites it. Returns `Ok(None)` when `static/vite` is absent.
pub(super) fn snapshot_frontend_bundle(
    root: &Path,
    scratch: &Path,
) -> Result<Option<PathBuf>, String> {
    let vite_dir = root.join(FRONTEND_REL_PATH);
    match fs::symlink_metadata(&vite_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to snapshot symlink {}",
                    vite_dir.display()
                ));
            }
            if !meta.is_dir() {
                return Err(format!(
                    "expected directory at {} before snapshotting",
                    vite_dir.display()
                ));
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("stat {}: {err}", vite_dir.display())),
    }
    let snapshot = frontend_snapshot_path(scratch);
    remove_path_if_exists(&snapshot)?;
    if let Err(err) = copy_tree_hardlink_or_copy(&vite_dir, &snapshot) {
        let _ = remove_path_if_exists(&snapshot);
        return Err(err);
    }
    Ok(Some(snapshot))
}

pub(super) fn restore_frontend_snapshot(root: &Path, snapshot: &Path) -> Result<(), String> {
    replace_dir_atomically(snapshot, &root.join(FRONTEND_REL_PATH))
}

/// Archive a hardlinked copy of `root/static/vite` into
/// `release_dir/frontend` so later rollbacks can restore the exact bundle
/// attested by that slot even across crashes or non-frontend deploys.
pub(super) fn archive_release_frontend(root: &Path, release_dir: &Path) -> Result<(), String> {
    replace_dir_atomically(
        &root.join(FRONTEND_REL_PATH),
        &release_dir.join(RELEASE_FRONTEND_DIR_NAME),
    )
}

/// Private output for a single ship. A builder may refresh mtimes, prune old
/// graphs or replace an existing file, so its seed must not alias live inodes.
pub(super) struct FrontendCandidate {
    stage: tempfile::TempDir,
    original: Option<Vec<u8>>,
    revision: Option<String>,
}

fn current_manifest(project: &Path) -> Result<Option<Vec<u8>>, String> {
    let path = project.join(FRONTEND_REL_PATH).join("manifest.json");
    match read_regular_nofollow_to_string_bounded(
        &path,
        crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64,
    ) {
        Ok(text) => Ok(Some(text.into_bytes())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", path.display())),
    }
}

fn frontend_build_lock(root: &Path) -> Result<fs::File, String> {
    let dir = root.join("data");
    fs::create_dir_all(&dir).map_err(|e| format!("prepare frontend lock: {e}"))?;
    let path = dir.join(".frontend-build.lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&path)
        .map_err(|e| format!("open frontend build lock: {e}"))?;
    super::inspect::lock_exclusive(&lock, &path)?;
    Ok(lock)
}

fn collect_regular_copy_pairs(
    src: &Path,
    dst: &Path,
    pairs: &mut Vec<(PathBuf, PathBuf)>,
) -> Result<(), String> {
    let src_meta = fs::symlink_metadata(src).map_err(|e| format!("stat {}: {e}", src.display()))?;
    if src_meta.file_type().is_symlink() {
        return Err(format!("refusing to copy symlink {}", src.display()));
    }
    if !src_meta.is_dir() {
        return Err(format!("expected directory at {}", src.display()));
    }
    fs::create_dir_all(dst).map_err(|e| format!("create dir {}: {e}", dst.display()))?;
    let entries = fs::read_dir(src).map_err(|e| format!("read dir {}: {e}", src.display()))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|e| format!("read entry in {}: {e}", src.display()))?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        let meta = fs::symlink_metadata(&src_path)
            .map_err(|e| format!("stat {}: {e}", src_path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            return Err(format!("refusing to copy symlink {}", src_path.display()));
        }
        if ft.is_dir() {
            collect_regular_copy_pairs(&src_path, &dst_path, pairs)?;
        } else if ft.is_file() {
            pairs.push((src_path, dst_path));
        } else {
            return Err(format!(
                "refusing to copy non-regular file {}",
                src_path.display()
            ));
        }
    }
    Ok(())
}

/// Copy a regular directory tree in parallel while preserving mtimes so a
/// private frontend candidate never aliases live inodes.
fn copy_tree_parallel_preserving_mtime(src: &Path, dst: &Path) -> Result<(), String> {
    let mut pairs = Vec::new();
    collect_regular_copy_pairs(src, dst, &mut pairs)?;
    if pairs.is_empty() {
        return Ok(());
    }
    let next_index = std::sync::atomic::AtomicUsize::new(0);
    let worker_count = thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(pairs.len());
    if worker_count <= 1 {
        for (from, to) in &pairs {
            fs::copy(from, to)
                .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
            let modified = fs::metadata(from)
                .and_then(|m| m.modified())
                .map_err(|e| format!("stat {}: {e}", from.display()))?;
            fs::File::open(to)
                .and_then(|f| f.set_modified(modified))
                .map_err(|e| format!("set mtime {}: {e}", to.display()))?;
        }
        return Ok(());
    }
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let pairs = &pairs;
            let next_index = &next_index;
            handles.push(scope.spawn(move || -> Result<(), String> {
                loop {
                    let idx = next_index.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((from, to)) = pairs.get(idx) else {
                        return Ok(());
                    };
                    fs::copy(from, to)
                        .map_err(|e| format!("copy {} -> {}: {e}", from.display(), to.display()))?;
                    let modified = fs::metadata(from)
                        .and_then(|m| m.modified())
                        .map_err(|e| format!("stat {}: {e}", from.display()))?;
                    fs::File::open(to)
                        .and_then(|f| f.set_modified(modified))
                        .map_err(|e| format!("set mtime {}: {e}", to.display()))?;
                }
            }));
        }
        let mut first_err: Option<String> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(err)) if first_err.is_none() => first_err = Some(err),
                Ok(Err(_)) => {}
                Err(_) if first_err.is_none() => {
                    first_err = Some("frontend staging copy worker panicked".to_owned())
                }
                Err(_) => {}
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    })
}

impl FrontendCandidate {
    pub(super) fn prepare(root: &Path, scratch: &Path) -> Result<Self, String> {
        let revision = root
            .join(".git")
            .try_exists()
            .map_err(|e| format!("check checkout: {e}"))?
            .then(|| git_head(root))
            .transpose()?;
        let stage = tempfile::Builder::new()
            .prefix("frontend-")
            .tempdir_in(scratch)
            .map_err(|e| format!("create frontend staging directory: {e}"))?;
        let _lock = frontend_build_lock(root)?;
        let live = root.join(FRONTEND_REL_PATH);
        match fs::symlink_metadata(&live) {
            Ok(_) => {
                copy_tree_parallel_preserving_mtime(&live, &stage.path().join(FRONTEND_REL_PATH))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("stat {}: {e}", live.display())),
        }
        let original = current_manifest(stage.path())?;
        Ok(Self {
            stage,
            original,
            revision,
        })
    }

    pub(super) fn path(&self) -> &Path {
        self.stage.path()
    }

    pub(super) fn activate(
        &self,
        root: &Path,
        scratch: &Path,
        expected: &Value,
        measure: &MeasureFrontendFn,
    ) -> Result<FrontendSnapshotGuard, String> {
        // Coordinate with prepare-frontend. Release this lock before calling
        // the manager, which can itself run a preflight against the checkout.
        let lock = frontend_build_lock(root)?;
        if current_manifest(root)? != self.original {
            return Err("live frontend changed during build; refusing to overwrite it".into());
        }
        if let Some(revision) = &self.revision {
            if git_head(root)? != *revision {
                return Err("HEAD moved before frontend activation".into());
            }
        }
        // Byte binding and supervisor activation can take time. Never install
        // a changed graph and rely on post-switch smoke to notice it.
        if measure(root, self.path())? != *expected {
            return Err("frontend-bundle-mismatch: staged files changed before activation".into());
        }
        let snapshot_dir = snapshot_frontend_bundle(root, scratch)?;
        let staged = self.path().join(FRONTEND_REL_PATH);
        let installed = current_manifest(self.path())?;
        replace_dir_atomically(&staged, &root.join(FRONTEND_REL_PATH))?;
        drop(lock);
        let guard = FrontendSnapshotGuard {
            root: root.to_owned(),
            installed,
            remove_on_drop: snapshot_dir.is_none(),
            snapshot_dir,
        };
        if measure(root, root)? != *expected {
            return Err(
                "frontend-bundle-mismatch: installed tree differs from staged bundle".into(),
            );
        }
        Ok(guard)
    }
}

/// The guard is armed only after a successful switch. Rollback also restores
/// the absence of a bundle on a first installation.
pub(super) struct FrontendSnapshotGuard {
    root: PathBuf,
    installed: Option<Vec<u8>>,
    snapshot_dir: Option<PathBuf>,
    remove_on_drop: bool,
}

impl FrontendSnapshotGuard {
    /// Disarm without deleting `scratch/prev-frontend` so a downstream
    /// post-restart rollback can still fall back to it for pre-fix slots.
    pub(super) fn disarm(&mut self) {
        self.snapshot_dir = None;
        self.remove_on_drop = false;
    }

    /// Disarm and delete `scratch/prev-frontend` once the frontend refresh has
    /// been committed and no fallback is needed.
    pub(super) fn commit_and_cleanup(&mut self) {
        self.remove_on_drop = false;
        if let Some(dir) = self.snapshot_dir.take() {
            let _ = remove_path_if_exists(&dir);
        }
    }
}

impl Drop for FrontendSnapshotGuard {
    fn drop(&mut self) {
        if !self.remove_on_drop && self.snapshot_dir.is_none() {
            return;
        }
        // Between cutover and smoke another prepare-frontend may have
        // installed a different graph. This guard owns only its own install.
        let _lock = match frontend_build_lock(&self.root) {
            Ok(lock) => lock,
            Err(err) => {
                eprintln!("[ship] error: frontend rollback lock failed: {err}");
                return;
            }
        };
        match current_manifest(&self.root) {
            Ok(manifest) if manifest == self.installed => (),
            Ok(_) => {
                eprintln!(
                    "[ship] frontend manifest changed after installation, leaving it in place"
                );
                return;
            }
            Err(err) => {
                eprintln!("[ship] error: frontend rollback check failed: {err}");
                return;
            }
        }
        if self.remove_on_drop {
            if let Err(err) = remove_path_if_exists(&self.root.join(FRONTEND_REL_PATH)) {
                eprintln!("[ship] error: remove failed first frontend: {err}");
            }
        }
        if let Some(dir) = self.snapshot_dir.take() {
            match restore_frontend_snapshot(&self.root, &dir) {
                Ok(()) => {
                    let _ = remove_path_if_exists(&dir);
                }
                Err(err) => {
                    eprintln!(
                        "[ship] error: failed to restore {} from {}: {err}",
                        self.root.join(FRONTEND_REL_PATH).display(),
                        dir.display()
                    );
                }
            }
        }
    }
}

pub(super) struct ActivatedRelease {
    pub(super) release_dir: PathBuf,
    pub(super) release_dir_s: String,
    pub(super) prev_slot: Option<PathBuf>,
    pub(super) expected_server_sha: String,
    pub(super) tofu_db_sha: String,
    pub(super) expected_manifest_sha: String,
    pub(super) live_pid: u32,
    pub(super) live_boot_id: String,
    pub(super) rust_build_ms: u64,
    pub(super) fe_build_ms: u64,
}

pub(super) type FrontendBuildFn = Box<dyn FnOnce(&Path, &Path, bool) -> Result<u64, String> + Send>;
type RustBuildFn = Box<dyn FnOnce(&Path, &[String], &Path) -> Result<u64, String>>;
type ReadHeadFn = Box<dyn FnOnce(&Path) -> Result<String, String>>;
pub(super) type MeasureFrontendFn = Box<dyn Fn(&Path, &Path) -> Result<Value, String>>;
type VerifyBytesFn =
    Box<dyn FnOnce(&Path, &Path, &str, &Value, &Path) -> Result<ByteBindingProof, String>>;
type PollDigestFn = Box<dyn FnOnce(&str, &str, Option<&str>) -> Result<(u32, String), String>>;

pub(super) struct PublishHooks {
    pub(super) build_frontend: FrontendBuildFn,
    pub(super) build_rust: RustBuildFn,
    pub(super) read_head: ReadHeadFn,
    pub(super) measure_frontend: MeasureFrontendFn,
    pub(super) verify_bytes: VerifyBytesFn,
    pub(super) poll_digest: PollDigestFn,
}

impl Default for PublishHooks {
    fn default() -> Self {
        Self {
            build_frontend: Box::new(build_frontend_stage),
            build_rust: Box::new(run_cargo_build),
            read_head: Box::new(git_head),
            measure_frontend: Box::new(measure_frontend_at),
            verify_bytes: Box::new(verify_release_bytes),
            poll_digest: Box::new(poll_live_digest),
        }
    }
}

pub(super) fn frontend_from(source: &Path) -> FrontendBuildFn {
    let source = source.to_owned();
    Box::new(move |_, output, quiet| build_frontend_stage(&source, output, quiet))
}

fn run_cargo_build(root: &Path, cargo_args: &[String], scratch: &Path) -> Result<u64, String> {
    build_to(root, cargo_args, scratch, &target_dir(root).join("ship"))
}

fn build_to(
    root: &Path,
    cargo_args: &[String],
    scratch: &Path,
    target: &Path,
) -> Result<u64, String> {
    let rs_start = Instant::now();
    let rs_out = Command::new("cargo")
        .args(cargo_args)
        .current_dir(root)
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TARGET_DIR", target)
        .env("TMPDIR", scratch)
        .output()
        .map_err(|e| format!("spawn cargo build: {e}"))?;
    let elapsed_ms = rs_start.elapsed().as_millis() as u64;
    if !rs_out.status.success() {
        return Err(format!(
            "cargo build failed:\n{}",
            tail_lines(&String::from_utf8_lossy(&rs_out.stderr), 30)
        ));
    }
    Ok(elapsed_ms)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_and_activate_release(
    root: &Path,
    source: &Path,
    plan: &ShipPlan,
    head_at_start: &str,
    server_url: &str,
    supervisor_url: &str,
    scratch: &Path,
    receipt_script: &Path,
    release_script: &Path,
    restart_script: &Path,
    manager_script: &Path,
    json_output: bool,
) -> Result<ActivatedRelease, String> {
    let rust_source = source.to_owned();
    build_and_activate_release_with(
        root,
        plan,
        head_at_start,
        server_url,
        supervisor_url,
        scratch,
        receipt_script,
        release_script,
        restart_script,
        manager_script,
        json_output,
        PublishHooks {
            build_frontend: frontend_from(source),
            build_rust: Box::new(move |live, args, scratch| {
                build_to(&rust_source, args, scratch, &target_dir(live).join("ship"))
            }),
            ..PublishHooks::default()
        },
    )
}

fn stage_binary_atomic(src: &Path, dst: &Path) -> Result<(), String> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let name = dst.file_name().and_then(|n| n.to_str()).unwrap_or("binary");
    let tmp = dst.with_file_name(format!(".{name}.prewarm-tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    fs::hard_link(src, &tmp)
        .or_else(|_| fs::copy(src, &tmp).map(|_| ()))
        .map_err(|e| {
            format!(
                "stage prewarmed {} -> {}: {e}",
                src.display(),
                dst.display()
            )
        })?;
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("publish prewarmed {}: {err}", dst.display()));
    }
    Ok(())
}

/// Reuse `tofu-manager`'s already-completed background prewarm generation when
/// the checkout is clean at `head_at_start`, the plan only needs runtime
/// binaries prewarm produces (`server` / `engine` / `sql-authority`), and every
/// required binary inside `target/tofu-managed-server/` verifies against its
/// declared SHA-256. Downstream `verify_release_bytes` still independently
/// binds the reused bytes to `head_at_start` before publication.
pub(super) fn try_reuse_prewarmed_generation(
    root: &Path,
    plan: &ShipPlan,
    head_at_start: &str,
) -> bool {
    if !plan.build.any_rust() || plan.build.tofu_db || plan.build.manager {
        return false;
    }
    if head_at_start.len() != 40 || !head_at_start.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    // Prewarm always compiles committed HEAD, so never reuse it when tracked
    // working-tree edits exist.
    match git_changed_files_since(root, Some(head_at_start)) {
        Ok(dirty) if dirty.is_empty() => {}
        _ => return false,
    }
    let managed_root = root.join("target/tofu-managed-server");
    let manifest_path = managed_root.join("generation.json");
    let Ok(manifest_text) = read_regular_nofollow_to_string_bounded(
        &manifest_path,
        crate::api_v4::MAX_STREAMING_BUDGET_BYTES as u64,
    ) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&manifest_text) else {
        return false;
    };
    if manifest.get("format").and_then(Value::as_str) != Some("tofu.runtime-generation/v1")
        || manifest.get("sourceRevision").and_then(Value::as_str) != Some(head_at_start)
    {
        return false;
    }
    let Some(binaries) = manifest.get("binaries").and_then(Value::as_object) else {
        return false;
    };
    let Ok(managed_root_canon) = fs::canonicalize(&managed_root) else {
        return false;
    };

    let mut needed: Vec<(&str, PathBuf, String)> = Vec::new();
    let roles: [(&str, bool); 3] = [
        ("tofu-server", plan.build.server),
        (
            "tofu-engine",
            plan.build.engine || plan.build.uses_multicall_engine(),
        ),
        ("tofu-sql-authority", plan.build.sql_authority),
    ];
    for (name, required) in roles {
        if !required {
            continue;
        }
        let Some(entry) = binaries.get(name).and_then(Value::as_object) else {
            return false;
        };
        let Some(raw_path) = entry.get("path").and_then(Value::as_str) else {
            return false;
        };
        let Some(expected_sha) = entry
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            return false;
        };
        let candidate_path = PathBuf::from(raw_path);
        let Ok(canon) = fs::canonicalize(&candidate_path) else {
            return false;
        };
        if !canon.starts_with(&managed_root_canon) || !tofu_bytes_util::is_executable_file(&canon) {
            return false;
        }
        needed.push((name, canon, expected_sha.to_owned()));
    }
    if needed.is_empty() {
        return false;
    }
    let paths: Vec<&Path> = needed.iter().map(|(_, p, _)| p.as_path()).collect();
    let Ok(digests) = hash_files_dedup(&paths) else {
        return false;
    };
    for ((_, _, expected_sha), (actual_sha, _)) in needed.iter().zip(digests.iter()) {
        if actual_sha != expected_sha {
            return false;
        }
    }
    let release_dir = target_dir(root).join("ship/release");
    for (name, src, _) in &needed {
        if stage_binary_atomic(src, &release_dir.join(name)).is_err() {
            return false;
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_and_activate_release_with(
    root: &Path,
    plan: &ShipPlan,
    head_at_start: &str,
    server_url: &str,
    supervisor_url: &str,
    scratch: &Path,
    receipt_script: &Path,
    release_script: &Path,
    restart_script: &Path,
    manager_script: &Path,
    json_output: bool,
    hooks: PublishHooks,
) -> Result<ActivatedRelease, String> {
    let PublishHooks {
        build_frontend,
        build_rust,
        read_head,
        measure_frontend,
        verify_bytes,
        poll_digest,
    } = hooks;
    let mut rust_build_ms = 0u64;
    let mut fe_build_ms = 0u64;

    let candidate = plan
        .build
        .frontend
        .then(|| FrontendCandidate::prepare(root, scratch))
        .transpose()?;
    let output = candidate.as_ref().map_or(root, FrontendCandidate::path);

    // ── Incremental or Full Rust (+ optional Frontend) Ship ─────────────────
    let reused_prewarm = try_reuse_prewarmed_generation(root, plan, head_at_start);
    let need_rust_build = plan.build.any_rust() && !reused_prewarm;
    if reused_prewarm && !json_output {
        eprintln!(
            "[ship] reusing verified prewarmed runtime generation for {} (0s Rust build)",
            short_hash(head_at_start)
        );
    }
    let cargo_args = if reused_prewarm {
        Vec::new()
    } else {
        plan.build.cargo_build_args()
    };
    if plan.build.frontend && need_rust_build {
        if !json_output {
            eprintln!(
                "[ship] building [{}] concurrently...",
                plan.build.built_roles().join(", ")
            );
        }
        // A scoped writer cannot outlive its staging tree, even if Cargo panics.
        let (rs_res, fe_res) = thread::scope(|scope| {
            let fe = scope.spawn(move || build_frontend(root, output, json_output));
            let rs = build_rust(root, &cargo_args, scratch);
            (
                rs,
                fe.join()
                    .unwrap_or_else(|_| Err("frontend build thread panicked".to_owned())),
            )
        });
        rust_build_ms = rs_res?;
        fe_build_ms = fe_res?;
    } else {
        if plan.build.frontend {
            fe_build_ms = build_frontend(root, output, json_output)?;
        }
        if need_rust_build {
            if !json_output {
                eprintln!("[ship] cargo {}", cargo_args.join(" "));
            }
            rust_build_ms = build_rust(root, &cargo_args, scratch)?;
        }
    }

    let head_at_finish = read_head(root)?;
    if head_at_finish != head_at_start {
        return Err(format!(
            "HEAD moved during build ({} -> {}); re-run `make ship` so published bytes match one clean tree",
            short_hash(head_at_start),
            short_hash(&head_at_finish)
        ));
    }

    let frontend_info = measure_frontend(root, output)?;
    let expected_manifest_sha = frontend_info
        .get("manifestSha256")
        .and_then(Value::as_str)
        .ok_or("missing frontend manifestSha256")?
        .to_owned();

    let release_dir = target_dir(root).join("ship/release");
    let link_multicall_alias = |alias: &str| -> Result<(), String> {
        let server_path = release_dir.join("tofu-server");
        if !server_path.is_file() {
            return Err(format!(
                "multicall source binary missing for {alias}: {}",
                server_path.display()
            ));
        }
        let alias_path = release_dir.join(alias);
        let tmp_link = release_dir.join(format!(".{alias}.multicall-tmp.{}", std::process::id()));
        let _ = fs::remove_file(&tmp_link);
        fs::hard_link(&server_path, &tmp_link)
            .or_else(|_| fs::copy(&server_path, &tmp_link).map(|_| ()))
            .map_err(|e| format!("hardlink multicall {alias} -> tofu-server: {e}"))?;
        fs::rename(&tmp_link, &alias_path).map_err(|e| format!("publish multicall {alias}: {e}"))
    };
    if plan.build.uses_multicall_engine() {
        link_multicall_alias("tofu-engine")?;
    }
    if plan.build.server {
        // Keep `tofu-mcp-host` synced as a 0-byte multicall hardlink to
        // `tofu-server` (single build truth; no standalone 142 MiB binary).
        link_multicall_alias("tofu-mcp-host")?;
    }
    let prev_slot = fs::canonicalize(root.join("data/releases/current")).ok();
    let pick_bin = |built: bool, target_name: &str, slot_name: &str| -> Result<PathBuf, String> {
        if built {
            let p = release_dir.join(target_name);
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!("expected built binary missing: {}", p.display()));
        }
        let slot_p = root.join("data/releases/current").join(slot_name);
        if slot_p.is_file() {
            return Ok(fs::canonicalize(&slot_p).unwrap_or(slot_p));
        }
        let fallback = release_dir.join(target_name);
        if fallback.is_file() {
            return Ok(fallback);
        }
        Err(format!("no binary available for {target_name}"))
    };

    let server_bin = pick_bin(plan.build.server, "tofu-server", "tofu-server")?;
    let engine_bin = pick_bin(
        plan.build.engine || plan.build.uses_multicall_engine(),
        "tofu-engine",
        "tofu-engine",
    )?;
    let sql_bin = pick_bin(
        plan.build.sql_authority,
        "tofu-sql-authority",
        "tofu-sql-authority",
    )?;
    let tofu_db_bin = if plan.build.tofu_db {
        let p = release_dir.join("tofu-db");
        if !p.is_file() {
            return Err(format!("expected built tofu-db missing: {}", p.display()));
        }
        Some(p)
    } else {
        let target_p = release_dir.join("tofu-db");
        if target_p.is_file() {
            Some(fs::canonicalize(&target_p).unwrap_or(target_p))
        } else {
            let slot_p = root.join("data/releases/current/tofu-db");
            slot_p
                .is_file()
                .then(|| fs::canonicalize(&slot_p).unwrap_or(slot_p))
        }
    };
    let manager_bin = if plan.build.manager {
        let p = release_dir.join("tofu-manager");
        if !p.is_file() {
            return Err(format!("expected built manager missing: {}", p.display()));
        }
        Some(p)
    } else if plan.activate_manager {
        let p = root.join("data/releases/manager-current/tofu-manager");
        if p.is_file() {
            Some(fs::canonicalize(&p).unwrap_or(p))
        } else {
            None
        }
    } else {
        None
    };

    // Hash every distinct release binary ONCE concurrently with `(dev, ino)`
    // hardlink deduplication (avoiding duplicate 154 MiB reads across
    // `tofu-server`/`tofu-engine` and between verify-plan & provenance).
    let mut role_paths: Vec<(&str, &Path)> = vec![
        ("server", &server_bin),
        ("engine", &engine_bin),
        ("sql-authority", &sql_bin),
    ];
    if let Some(p) = tofu_db_bin.as_deref() {
        role_paths.push(("tofu-db", p));
    }
    if let Some(p) = manager_bin.as_deref() {
        role_paths.push(("manager", p));
    }
    let hash_paths: Vec<&Path> = role_paths.iter().map(|(_, p)| *p).collect();
    let digests = hash_files_dedup(&hash_paths)?;
    let expected_server_sha = digests[0].0.clone();
    let engine_sha = digests[1].0.clone();
    let verify_script = root.join("scripts/release_build_verify.cjs");
    let verify_plan = build_verify_plan_json(
        &server_bin,
        &expected_server_sha,
        &engine_bin,
        &engine_sha,
        &sql_bin,
        tofu_db_bin.as_deref(),
        manager_bin.as_deref(),
    );
    if !json_output {
        eprintln!(
            "[ship] verifying byte binding against {}...",
            short_hash(head_at_start)
        );
    }
    let binding = verify_bytes(root, &verify_script, head_at_start, &verify_plan, scratch)?;
    let file_artifacts: Vec<(&str, &Path, &str, u64)> = role_paths
        .iter()
        .zip(digests.iter())
        .map(|((role, path), (sha, size))| (*role, *path, sha.as_str(), *size))
        .collect();
    let provenance_json = build_provenance_json_with_digests(
        head_at_start,
        &head_at_finish,
        &cargo_args,
        &file_artifacts,
        &frontend_info,
        &binding,
    );

    // Publish release slot atomically via existing release_server.sh --no-restart.
    let mut pub_args = vec![
        server_bin.to_string_lossy().into_owned(),
        "--engine".to_owned(),
        engine_bin.to_string_lossy().into_owned(),
        "--sql-authority".to_owned(),
        sql_bin.to_string_lossy().into_owned(),
        "--source-revision".to_owned(),
        head_at_start.to_owned(),
        "--no-restart".to_owned(),
    ];
    if let Some(ref mgr) = manager_bin {
        pub_args.push("--manager".to_owned());
        pub_args.push(mgr.to_string_lossy().into_owned());
    }
    if !json_output {
        eprintln!(
            "[ship] publishing release slot {}...",
            short_hash(&expected_server_sha)
        );
    }
    run_script_checked(root, release_script, &pub_args, &[], scratch)?;

    let release_dir = fs::canonicalize(root.join("data/releases/current"))
        .map_err(|e| format!("resolve published release slot: {e}"))?;
    let release_dir_s = release_dir.to_string_lossy().into_owned();
    let prov_str = provenance_json.to_string();
    run_script_checked(
        root,
        receipt_script,
        &[
            "provenance".to_owned(),
            "--release-dir".to_owned(),
            release_dir_s.clone(),
        ],
        &[("DEPLOY_RECEIPT_BUILD", &prov_str)],
        scratch,
    )?;

    // Activate manager if published/changed.
    if manager_bin.is_some() {
        if !json_output {
            eprintln!("[ship] activating published tofu-manager...");
        }
        let act_out = Command::new(manager_script)
            .args([
                "activate",
                "--project",
                &root.to_string_lossy(),
                "--supervisor",
                supervisor_url,
                "--published",
                &root
                    .join("data/releases/manager-current/tofu-manager")
                    .to_string_lossy(),
                "--json",
            ])
            .current_dir(root)
            .env("TMPDIR", scratch)
            .output()
            .map_err(|e| format!("spawn manager_activation.sh: {e}"))?;
        let act_json: Value = serde_json::from_slice(&act_out.stdout).unwrap_or_else(|_| json!({}));
        let pub_sha = act_json
            .get("publishedSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let run_sha = act_json
            .get("runningSha256")
            .and_then(Value::as_str)
            .unwrap_or("");
        let run_pid = act_json
            .get("runningPid")
            .and_then(Value::as_u64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        let run_exe = act_json
            .get("runningExe")
            .and_then(Value::as_str)
            .unwrap_or("");
        let evidence = act_json
            .get("evidence")
            .and_then(Value::as_str)
            .unwrap_or("");
        let trusted_evidence = matches!(evidence, "health-self-report" | "proc-exe");
        let active = act_json.get("active").and_then(Value::as_bool) == Some(true)
            && trusted_evidence
            && !pub_sha.is_empty()
            && run_sha == pub_sha;
        let activation_state = if active {
            "active"
        } else if act_json.get("reason").and_then(Value::as_str) == Some("stale")
            || act_json.get("activation").and_then(Value::as_str) == Some("stale")
        {
            "stale"
        } else {
            "unmeasured"
        };
        let _ = Command::new(receipt_script)
            .args([
                "manager",
                "--release-dir",
                &release_dir_s,
                "--published-sha",
                pub_sha,
                "--running-sha",
                run_sha,
                "--running-pid",
                &run_pid,
                "--running-exe",
                run_exe,
                "--evidence",
                evidence,
                "--activation",
                activation_state,
            ])
            .current_dir(root)
            .env("TMPDIR", scratch)
            .output();
        if !active {
            return Err(format!(
                "published manager {} did not activate (state: {activation_state}, evidence: {evidence}, running: {})",
                short_hash(pub_sha),
                short_hash(run_sha)
            ));
        }
    }

    // Only now may a browser see the new Vite graph. The restart preflight
    // needs the measured bundle in the checkout and may reuse it directly.
    let mut fe_snapshot = match candidate.as_ref() {
        Some(c) => Some(c.activate(root, scratch, &frontend_info, &measure_frontend)?),
        None => {
            // Snapshot `static/vite` even when reusing the existing frontend so
            // post-restart rollback still has `scratch/prev-frontend` if the
            // prior slot predates archived `frontend/` directories.
            snapshot_frontend_bundle(root, scratch)?;
            None
        }
    };
    // Archive into the slot immediately after activation so a failed or
    // timed-out restart still leaves `<slot>/frontend/` intact for rollbacks.
    archive_release_frontend(output, &release_dir)?;

    // Record restarting + trigger supervisor restart (unless already serving exact digest).
    let _ = run_script_checked(
        root,
        receipt_script,
        &[
            "stage".to_owned(),
            "--release-dir".to_owned(),
            release_dir_s.clone(),
            "--state".to_owned(),
            "restarting".to_owned(),
            "--detail".to_owned(),
            format!("tofu-xtask ship restarting tofu-server onto {expected_server_sha}"),
        ],
        &[],
        scratch,
    );

    let pre_restart_health = http_get_json(server_url, "/api/health").ok();
    let pre_restart_boot_id = pre_restart_health
        .as_ref()
        .and_then(|(_, h)| h.get("bootId").and_then(Value::as_str))
        .map(str::to_owned);
    let already_serving = !plan.build.engine
        && !plan.build.sql_authority
        && !plan.build.tofu_db
        && pre_restart_health
            .as_ref()
            .and_then(|(_, h)| {
                h.pointer("/codeFingerprint/digest")
                    .and_then(Value::as_str)
                    .map(|d| d == expected_server_sha)
            })
            .unwrap_or(false);

    let mut restart_http_status = String::new();
    if !already_serving {
        if !json_output {
            eprintln!(
                "[ship] restarting tofu-server onto {}...",
                short_hash(&expected_server_sha)
            );
        }
        let status_file = scratch.join("restart-status");
        run_script_checked(
            root,
            restart_script,
            &[
                "--supervisor".to_owned(),
                supervisor_url.to_owned(),
                "--server".to_owned(),
                server_url.to_owned(),
                "--expected-sha".to_owned(),
                expected_server_sha.clone(),
                "--project".to_owned(),
                root.to_string_lossy().into_owned(),
                "--status-file".to_owned(),
                status_file.to_string_lossy().into_owned(),
            ],
            &[],
            scratch,
        )?;
        restart_http_status = fs::read_to_string(&status_file)
            .unwrap_or_default()
            .trim()
            .to_owned();
    }

    // Wait for live digest proof (and a fresh bootId whenever a restart was requested).
    let (live_pid, live_boot_id) = poll_digest(
        server_url,
        &expected_server_sha,
        if already_serving {
            None
        } else {
            pre_restart_boot_id.as_deref()
        },
    )?;
    let mut restarted_args = vec![
        "restarted".to_owned(),
        "--release-dir".to_owned(),
        release_dir_s.clone(),
        "--live-digest".to_owned(),
        expected_server_sha.clone(),
    ];
    if already_serving {
        restarted_args.push("--already-serving".to_owned());
    } else if !restart_http_status.is_empty() {
        restarted_args.push("--http-status".to_owned());
        restarted_args.push(restart_http_status.clone());
    }
    let _ = run_script_checked(root, receipt_script, &restarted_args, &[], scratch);

    let tofu_db_sha = project_status(root, supervisor_url)
        .and_then(|status| running_storage_sha(&status, live_pid, &expected_server_sha))
        .unwrap_or_default();
    if let Some(guard) = fe_snapshot.as_mut() {
        guard.disarm();
    }
    Ok(ActivatedRelease {
        release_dir,
        release_dir_s,
        prev_slot,
        expected_server_sha,
        tofu_db_sha,
        expected_manifest_sha,
        live_pid,
        live_boot_id,
        rust_build_ms,
        fe_build_ms,
    })
}
