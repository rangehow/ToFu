//! Pure-Rust Git/FS orchestration engines for Batch 1C:
//! `integration_radar.py`, `merge_queue.py`, `green_spine.py`,
//! `verification.py`, `landing_verification.py`, `lane_cli.py`, and
//! `task_spares.py`.
//!
//! Zero `unsafe`, zero new Cargo crates.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::deep_retire_part3::radar_locate_rel;
use crate::deep_retire_part4::{gs_candidate_binaries, lv_native_engine_candidates};
use crate::delivery_verify_core::{
    lv_bridge_deps, lv_invalidate_bytecode, radar_find_checkout, ts_has_unfinished_op,
    ts_list_spares, ts_spare_head,
};
use crate::error::{ProjectError, ProjectResult};
use crate::git_landing_engine::gi_output_family;
use crate::git_lanes_engine;
use crate::landing_core::imp_parse_ls_tree;
use crate::landing_ops_core::{
    mq_atomic_write, mq_build_submit_record, mq_read_doc, mq_shape_record,
};
use crate::radar_queue_core::{
    mq_fingerprint, mq_paths_fingerprint, mq_refusal_paths, mq_repair_accepted,
    radar_format_landed_advice, radar_head_of, radar_resolve_ref,
};
use crate::workspace_meta::wt_worktree_with_branch;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> ProjectResult<Self> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = base.join(format!("{prefix}{pid}-{seq}"));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self(candidate)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(ProjectError::os(format!(
                        "failed to create temp dir {}: {e}",
                        candidate.display()
                    )));
                }
            }
        }
        Err(ProjectError::os("failed to allocate temp dir"))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

struct CmdOut {
    code: i32,
    stdout: String,
    stderr: String,
}

fn run_git_clean(
    cwd: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
    literal_pathspecs: bool,
    no_hooks_fsmonitor: bool,
) -> ProjectResult<CmdOut> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in caller_env {
        if !k.starts_with("GIT_") {
            cmd.env(k, v);
        }
    }
    cmd.env("LC_ALL", "C");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    if literal_pathspecs {
        cmd.arg("--literal-pathspecs");
    }
    if no_hooks_fsmonitor {
        cmd.args(["-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"]);
    }
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| ProjectError::os(format!("failed to run git: {e}")))?;
    Ok(CmdOut {
        code: out.status.code().unwrap_or(1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Run a Git command that reads the index against a private copied index so we
/// never take or refresh the checkout's own `index.lock` (matching
/// `git_inspection_execution.prepare_git_index_read`).
fn run_git_with_private_index(
    cwd: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    literal_pathspecs: bool,
) -> ProjectResult<CmdOut> {
    let idx_out = run_git_clean(
        cwd,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        caller_env,
        &[],
        false,
        true,
    )?;
    let _guard: Option<TempDirGuard>;
    let mut extra_storage: Option<String> = None;
    if idx_out.code == 0 {
        let src = PathBuf::from(idx_out.stdout.trim());
        if src.is_file() {
            let tmp = TempDirGuard::new("tofu-git-idx-")?;
            let dst = tmp.path().join("index");
            if fs::copy(&src, &dst).is_ok() {
                if let Ok(meta) = fs::metadata(&src) {
                    if let Ok(mt) = meta.modified() {
                        if let Ok(f) = fs::OpenOptions::new().write(true).open(&dst) {
                            let _ = f.set_modified(mt);
                        }
                    }
                }
                extra_storage = Some(dst.to_string_lossy().into_owned());
                _guard = Some(tmp);
            } else {
                _guard = None;
            }
        } else {
            _guard = None;
        }
    } else {
        _guard = None;
    }
    let extra: Vec<(&str, &str)> = match extra_storage.as_deref() {
        Some(p) => vec![("GIT_INDEX_FILE", p)],
        None => Vec::new(),
    };
    run_git_clean(cwd, args, caller_env, &extra, literal_pathspecs, true)
}

fn is_executable_file(p: &Path) -> bool {
    let Ok(meta) = fs::metadata(p) else {
        return false;
    };
    meta.is_file() && (meta.permissions().mode() & 0o111 != 0)
}

// ═════════════════════════════════════════════════════════════════════════════
// 1. integration_radar.py pure-Rust Git & grouping ops
// ═════════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn radar_merge_base_rust(
    root: &str,
    git_dir: &str,
    common_dir: &str,
    trunk: &str,
    cached_head: Option<&str>,
    cached_trunk: Option<&str>,
    cached_base: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let head = radar_head_of(git_dir, common_dir);
    let trunk_sha = radar_resolve_ref(common_dir, trunk);
    if head.is_empty() || trunk_sha.is_empty() {
        return Ok(json!({ "base": "", "trunk_sha": "", "head": "", "cache_update": false }));
    }
    if cached_head == Some(head.as_str()) && cached_trunk == Some(trunk_sha.as_str()) {
        if let Some(b) = cached_base {
            return Ok(json!({ "base": b, "trunk_sha": trunk_sha, "head": head, "cache_update": false }));
        }
    }
    let base = if head == trunk_sha {
        head.clone()
    } else {
        let out = run_git_clean(
            Path::new(root),
            &["merge-base", &head, &trunk_sha],
            env,
            &[],
            true,
            false,
        )?;
        if out.code == 0 {
            out.stdout.trim().to_owned()
        } else {
            String::new()
        }
    };
    let cache_update = !base.is_empty();
    Ok(json!({
        "base": base,
        "trunk_sha": trunk_sha,
        "head": head,
        "cache_update": cache_update,
    }))
}

pub fn radar_live_paths_rust(
    root: &str,
    base: &str,
    wanted: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Option<Vec<String>>> {
    if wanted.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let root_p = Path::new(root);
    let mut diff_args = vec!["diff", "--name-only", "--no-renames", "-z", base, "--"];
    for w in wanted {
        diff_args.push(w.as_str());
    }
    let changed = run_git_with_private_index(root_p, &diff_args, env, true)?;
    if changed.code != 0 {
        return Ok(None);
    }
    let mut ls_args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    for w in wanted {
        ls_args.push(w.as_str());
    }
    let untracked = run_git_with_private_index(root_p, &ls_args, env, true)?;
    if untracked.code != 0 {
        return Ok(None);
    }
    let wanted_set: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut found = BTreeSet::new();
    for item in changed
        .stdout
        .split('\0')
        .chain(untracked.stdout.split('\0'))
    {
        if !item.is_empty() && wanted_set.contains(item) {
            found.insert(item.to_owned());
        }
    }
    Ok(Some(found.into_iter().collect()))
}

#[allow(clippy::too_many_arguments)]
pub fn radar_landed_advice_rust(
    checkout_root: &str,
    trunk: &str,
    base: &str,
    trunk_sha: &str,
    written: &[String],
    seen: &HashSet<String>,
    now_ms: i64,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let root_p = Path::new(checkout_root);
    let range = format!("{base}..{trunk_sha}");
    let mut advice = Vec::new();
    let mut newly_seen = Vec::new();
    for rel in written {
        let marker = format!("{checkout_root}\0{rel}\0{trunk_sha}");
        if seen.contains(&marker) {
            continue;
        }
        newly_seen.push(marker);
        let out = run_git_clean(
            root_p,
            &[
                "log",
                "--no-merges",
                "--format=%h%x1f%ct%x1f%s",
                &range,
                "--",
                rel,
            ],
            env,
            &[],
            true,
            false,
        )?;
        if out.code != 0 {
            continue;
        }
        if let Some(fmt) = radar_format_landed_advice(
            checkout_root,
            rel,
            trunk,
            base,
            trunk_sha,
            &out.stdout,
            now_ms,
        ) {
            advice.push(json!([fmt["key"], fmt["advice"]]));
        }
    }
    Ok(json!({ "advice": advice, "newly_seen": newly_seen }))
}

pub fn radar_group_written_rust(
    base_dir: &str,
    paths: &[String],
    ceiling_env: &str,
) -> Vec<Value> {
    let base_p = Path::new(base_dir);
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, (Value, Vec<String>)> = HashMap::new();
    for raw in paths {
        let cand = Path::new(raw);
        let target = if cand.is_absolute() {
            cand.to_path_buf()
        } else {
            base_p.join(cand)
        };
        let Some(parent) = target.parent() else {
            continue;
        };
        let Some(name) = target.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let parent_str = parent.to_string_lossy();
        let chk = radar_find_checkout(&parent_str, ceiling_env);
        if chk.is_null() {
            continue;
        }
        let chk_root = chk
            .get("root")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let parent_real = fs::canonicalize(parent)
            .unwrap_or_else(|_| parent.to_path_buf())
            .to_string_lossy()
            .into_owned();
        let Some(rel) = radar_locate_rel(&parent_real, name, &chk_root) else {
            continue;
        };
        if gi_output_family(&rel).is_some() {
            continue;
        }
        if !groups.contains_key(&chk_root) {
            order.push(chk_root.clone());
            groups.insert(chk_root.clone(), (chk, Vec::new()));
        }
        if let Some((_, list)) = groups.get_mut(&chk_root) {
            if !list.contains(&rel) {
                list.push(rel);
            }
        }
    }
    order
        .into_iter()
        .filter_map(|k| {
            groups
                .remove(&k)
                .map(|(chk, written)| json!({ "checkout": chk, "written": written }))
        })
        .collect()
}

// ═════════════════════════════════════════════════════════════════════════════
// 2. merge_queue.py pure-Rust Git & state ops
// ═════════════════════════════════════════════════════════════════════════════

fn mq_rev_rust(cwd: &Path, revision: &str, env: &HashMap<String, String>) -> ProjectResult<String> {
    let spec = format!("{revision}^{{commit}}");
    Ok(
        run_git_clean(cwd, &["rev-parse", "--verify", "--quiet", &spec], env, &[], false, true)?
            .stdout
            .trim()
            .to_owned(),
    )
}

pub fn mq_submit_prepare_rust(
    top: &str,
    common: &str,
    branch: &str,
    source_tip: &str,
    checkout: &str,
    lane_parents: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let branch_clean = branch.trim();
    if branch_clean.is_empty() {
        return Err(ProjectError::runtime("a merge queue intent needs a branch"));
    }
    let top_p = Path::new(top);
    let source = if !source_tip.is_empty() {
        source_tip.to_owned()
    } else {
        mq_rev_rust(top_p, branch_clean, env)?
    };
    if source.is_empty() {
        return Err(ProjectError::runtime(format!(
            "branch {branch_clean} does not name a commit"
        )));
    }
    let lane_root: Option<String> = if !checkout.is_empty() {
        Some(checkout.to_owned())
    } else {
        let branch_ref = format!("refs/heads/{branch_clean}");
        wt_worktree_with_branch(common, &branch_ref)?.filter(|found| {
            let real = fs::canonicalize(found).unwrap_or_else(|_| PathBuf::from(found));
            real.parent()
                .map(|p| {
                    let ps = p.to_string_lossy();
                    lane_parents.iter().any(|lp| lp == ps.as_ref())
                })
                .unwrap_or(false)
        })
    };
    let trunk = mq_rev_rust(top_p, "HEAD", env)?;
    let fingerprint = mq_fingerprint(&trunk, &source, "");
    Ok(json!({
        "branch": branch_clean,
        "source": source,
        "lane_root": lane_root,
        "trunk": trunk,
        "fingerprint": fingerprint,
    }))
}

#[allow(clippy::too_many_arguments)]
pub fn mq_write_submit_rust(
    queue_file: &str,
    branch: &str,
    checkout: &str,
    owner: &str,
    owner_user_id: i64,
    source: &str,
    trunk: &str,
    reason: &str,
    fingerprint: &str,
    now: i64,
) -> ProjectResult<Value> {
    let mut doc = mq_read_doc(queue_file)?;
    let records_obj = doc
        .get_mut("records")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| ProjectError::runtime("invalid merge queue document"))?;
    let old = records_obj
        .get(branch)
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let record = mq_build_submit_record(
        &old,
        branch,
        checkout,
        owner,
        owner_user_id,
        source,
        trunk,
        reason,
        fingerprint,
        now,
    );
    records_obj.insert(branch.to_owned(), record.clone());
    mq_atomic_write(queue_file, &doc)?;
    Ok(mq_shape_record(&record, branch))
}

pub fn mq_clear_rust(
    queue_file: &str,
    top: &str,
    branch: &str,
    through: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let mut doc = mq_read_doc(queue_file)?;
    let Some(records_obj) = doc.get_mut("records").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let Some(record) = records_obj.get(branch).and_then(Value::as_object) else {
        return Ok(false);
    };
    let source = record
        .get("sourceTip")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !through.is_empty() && !source.is_empty() && source != through {
        let anc = run_git_clean(
            Path::new(top),
            &["merge-base", "--is-ancestor", source, through],
            env,
            &[],
            false,
            true,
        )?;
        if anc.code != 0 {
            return Ok(false);
        }
    }
    records_obj.remove(branch);
    mq_atomic_write(queue_file, &doc)?;
    Ok(true)
}

pub fn mq_save_rust(
    queue_file: &str,
    branch: &str,
    changes: &Map<String, Value>,
    now: i64,
) -> ProjectResult<bool> {
    let mut doc = mq_read_doc(queue_file)?;
    let Some(records_obj) = doc.get_mut("records").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let Some(record) = records_obj.get_mut(branch).and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    for (k, v) in changes {
        record.insert(k.clone(), v.clone());
    }
    record.insert("updatedAt".to_owned(), json!(now));
    record.insert("heartbeatAt".to_owned(), json!(now));
    mq_atomic_write(queue_file, &doc)?;
    Ok(true)
}

pub fn mq_drain_prepare_rust(
    queue_file: &str,
    top: &str,
    now: i64,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let mut doc = mq_read_doc(queue_file)?;
    let mut changed = false;
    let mut rows: Vec<(i64, String)> = Vec::new();
    if let Some(records_obj) = doc.get_mut("records").and_then(Value::as_object_mut) {
        for (branch, val) in records_obj.iter_mut() {
            if let Some(obj) = val.as_object_mut() {
                if obj.get("state").and_then(Value::as_str) == Some("processing") {
                    obj.insert("state".to_owned(), Value::String("queued".to_owned()));
                    obj.insert("updatedAt".to_owned(), json!(now));
                    obj.insert("heartbeatAt".to_owned(), json!(now));
                    changed = true;
                }
                let submitted = obj.get("submittedAt").and_then(Value::as_i64).unwrap_or(0);
                rows.push((submitted, branch.clone()));
            }
        }
    }
    if changed {
        mq_atomic_write(queue_file, &doc)?;
    }
    rows.sort();
    let branches: Vec<String> = rows.into_iter().map(|(_, b)| b).collect();
    let sym = run_git_clean(
        Path::new(top),
        &["symbolic-ref", "-q", "--short", "HEAD"],
        env,
        &[],
        false,
        true,
    )?;
    let trunk_branch = if sym.stdout.trim().is_empty() {
        "the shared branch".to_owned()
    } else {
        sym.stdout.trim().to_owned()
    };
    Ok(json!({
        "branches": branches,
        "trunk_branch": trunk_branch,
    }))
}

pub fn mq_process_precheck_rust(
    queue_file: &str,
    top: &str,
    branch: &str,
    now: i64,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let doc = mq_read_doc(queue_file)?;
    let Some(record) = doc
        .get("records")
        .and_then(Value::as_object)
        .and_then(|m| m.get(branch))
        .filter(|v| v.is_object())
        .cloned()
    else {
        return Ok(json!({ "action": "none" }));
    };
    let top_p = Path::new(top);
    let trunk = mq_rev_rust(top_p, "HEAD", env)?;
    let source = mq_rev_rust(top_p, branch, env)?;
    if source.is_empty() {
        return Ok(json!({ "action": "clear", "through": "" }));
    }
    let anc = run_git_clean(
        top_p,
        &["merge-base", "--is-ancestor", &source, &trunk],
        env,
        &[],
        false,
        true,
    )?;
    if anc.code == 0 {
        return Ok(json!({ "action": "clear", "through": "" }));
    }
    let reason = record
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("");
    let fingerprint = if reason == "checkout_busy" {
        let raw_paths: Vec<String> = record
            .get("paths")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let cleaned = mq_refusal_paths(&raw_paths);
        let pfp = mq_paths_fingerprint(top, &cleaned);
        mq_fingerprint(&trunk, &source, &pfp)
    } else {
        mq_fingerprint(&trunk, &source, "")
    };
    let state = record
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("queued");
    let rec_fp = record
        .get("fingerprint")
        .and_then(Value::as_str)
        .unwrap_or("");
    if state == "blocked" && rec_fp == fingerprint {
        if matches!(reason, "conflict" | "verification") && !mq_repair_accepted(&record) {
            return Ok(json!({
                "action": "repair_only",
                "record": record,
                "fingerprint": fingerprint,
            }));
        }
        return Ok(json!({ "action": "skip" }));
    }
    let attempts = record.get("attempts").and_then(Value::as_i64).unwrap_or(0) + 1;
    let mut changes = Map::new();
    changes.insert("state".to_owned(), Value::String("processing".to_owned()));
    changes.insert("reason".to_owned(), Value::String(String::new()));
    changes.insert("paths".to_owned(), json!([]));
    changes.insert("fingerprint".to_owned(), Value::String(fingerprint.clone()));
    changes.insert("attempts".to_owned(), json!(attempts));
    changes.insert("startedAt".to_owned(), json!(now));
    changes.insert("heartbeatAt".to_owned(), json!(now));
    Ok(json!({
        "action": "land",
        "trunk": trunk,
        "source": source,
        "fingerprint": fingerprint,
        "start_changes": Value::Object(changes),
    }))
}

pub fn mq_repair_command_id(top: &str, branch: &str, fingerprint: &str) -> String {
    let body = json!([top, branch, fingerprint]).to_string();
    let mut h = Sha256::new();
    h.update(body.as_bytes());
    format!("merge-queue-repair:{:x}", h.finalize())
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. green_spine.py pure-Rust `tofu-land` locator + exec
// ═════════════════════════════════════════════════════════════════════════════

pub fn gs_locate_binary_rust(
    override_bin: &str,
    code_root: &str,
    repo_path: Option<&str>,
    which_bin: Option<&str>,
    build_if_missing: bool,
) -> ProjectResult<String> {
    let candidates = gs_candidate_binaries(override_bin, code_root, repo_path, which_bin);
    for c in candidates {
        if is_executable_file(Path::new(&c)) {
            return Ok(c);
        }
    }
    if !build_if_missing {
        return Err(ProjectError::runtime(
            "tofu-land binary not found; build packages/tofu-workspace first",
        ));
    }
    let manifest = Path::new(code_root)
        .join("packages")
        .join("tofu-workspace")
        .join("Cargo.toml");
    if !manifest.is_file() {
        return Err(ProjectError::runtime(format!(
            "tofu-workspace manifest missing at {}",
            manifest.display()
        )));
    }
    let manifest_dir = manifest.parent().unwrap_or_else(|| Path::new(code_root));
    let mut last_err = String::new();
    for extra in [&["--offline"][..], &[][..]] {
        let mut cmd = Command::new("cargo");
        cmd.current_dir(manifest_dir);
        cmd.args(["build", "--release", "--locked"]);
        cmd.args(extra);
        cmd.args(["--bin", "tofu-land", "--manifest-path"]);
        cmd.arg(&manifest);
        cmd.stdin(Stdio::null());
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());
        if let Ok(out) = cmd.output() {
            if out.status.code() == Some(0) {
                let built = manifest_dir
                    .join("target")
                    .join("release")
                    .join("tofu-land");
                if is_executable_file(&built) {
                    return Ok(built.to_string_lossy().into_owned());
                }
            } else {
                last_err = String::from_utf8_lossy(&out.stderr).trim().to_owned();
            }
        }
    }
    Err(ProjectError::runtime(format!(
        "building tofu-land failed: {}",
        truncate_chars(&last_err, 600)
    )))
}

pub fn gs_exec_rust(binary: &str, repo_path: &str, args: &[String]) -> ProjectResult<Value> {
    let mut cmd = Command::new(binary);
    cmd.arg("--repo").arg(repo_path).args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| ProjectError::runtime(format!("tofu-land spawn failed: {e}")))?;
    if out.status.code() != Some(0) {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let raw = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let head_args = args.iter().take(2).cloned().collect::<Vec<_>>().join(" ");
        return Err(ProjectError::runtime(format!(
            "tofu-land {head_args} failed: {}",
            truncate_chars(raw, 800)
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let data: Value = serde_json::from_str(&stdout)
        .map_err(|e| ProjectError::runtime(format!("tofu-land emitted invalid JSON: {e}")))?;
    if !data.is_object() {
        return Err(ProjectError::runtime(
            "tofu-land returned non-object JSON payload",
        ));
    }
    Ok(data)
}

// ═════════════════════════════════════════════════════════════════════════════
// 4. verification.py & landing_verification.py pure-Rust Git ops
// ═════════════════════════════════════════════════════════════════════════════

pub fn ver_repo_top_rust(top: &str, env: &HashMap<String, String>) -> ProjectResult<String> {
    let out = run_git_clean(
        Path::new(top),
        &["rev-parse", "--show-toplevel"],
        env,
        &[],
        false,
        true,
    )?;
    if out.code != 0 {
        return Err(ProjectError::runtime(format!(
            "git rev-parse failed: {}",
            truncate_chars(out.stderr.trim(), 600)
        )));
    }
    Ok(out.stdout.trim().to_owned())
}

pub fn ver_snapshot_rust(root: &str, env: &HashMap<String, String>) -> ProjectResult<Value> {
    let cap = git_lanes_engine::lanes_capture_working_tree(root, env)?;
    let head = cap.get("head").and_then(Value::as_str).unwrap_or("").to_owned();
    let tree = cap.get("tree").and_then(Value::as_str).unwrap_or("").to_owned();
    let root_p = Path::new(root);
    let head_tree = run_git_clean(
        root_p,
        &["rev-parse", &format!("{head}^{{tree}}")],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    if tree == head_tree {
        return Ok(json!({ "head": head, "tree": tree, "revision": head }));
    }
    let timestamp = run_git_clean(
        root_p,
        &["show", "-s", "--format=%ct", &head],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    let date_val = format!("@{timestamp} +0000");
    let extra = [
        ("GIT_AUTHOR_NAME", "Tofu Verification"),
        ("GIT_AUTHOR_EMAIL", "verification@tofu.local"),
        ("GIT_COMMITTER_NAME", "Tofu Verification"),
        ("GIT_COMMITTER_EMAIL", "verification@tofu.local"),
        ("GIT_AUTHOR_DATE", date_val.as_str()),
        ("GIT_COMMITTER_DATE", date_val.as_str()),
    ];
    let rev_out = run_git_clean(
        root_p,
        &["commit-tree", &tree, "-p", &head, "-m", "Verification snapshot"],
        env,
        &extra,
        false,
        true,
    )?;
    if rev_out.code != 0 {
        return Err(ProjectError::runtime(format!(
            "git commit-tree failed: {}",
            truncate_chars(rev_out.stderr.trim(), 600)
        )));
    }
    Ok(json!({
        "head": head,
        "tree": tree,
        "revision": rev_out.stdout.trim(),
    }))
}

pub fn ver_changed_paths_rust(
    root: &str,
    head: &str,
    tree: &str,
    base: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let root_p = Path::new(root);
    let resolved_base = if let Some(b) = base {
        let spec = format!("{b}^{{commit}}");
        let rev = run_git_clean(
            root_p,
            &["rev-parse", "--verify", "--end-of-options", &spec],
            env,
            &[],
            false,
            true,
        )?;
        if rev.code != 0 {
            return Err(ProjectError::value(format!("invalid comparison base: {b}")));
        }
        run_git_clean(
            root_p,
            &["merge-base", rev.stdout.trim(), head],
            env,
            &[],
            false,
            true,
        )?
        .stdout
        .trim()
        .to_owned()
    } else {
        head.to_owned()
    };
    let diff = run_git_clean(
        root_p,
        &["diff", "--name-only", "--no-renames", "-z", &resolved_base, tree, "--"],
        env,
        &[],
        false,
        true,
    )?;
    let mut changed: Vec<String> = diff
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    changed.sort();
    Ok(json!({ "base": resolved_base, "changed": changed }))
}

pub fn lv_check_snapshot_rust(
    root: &str,
    tree: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let root_p = Path::new(root);
    let diff = run_git_with_private_index(
        root_p,
        &["diff", "--quiet", "--no-ext-diff", "--no-textconv", tree, "--"],
        env,
        false,
    )?;
    if diff.code != 0 {
        return Ok(false);
    }
    let untracked = run_git_with_private_index(
        root_p,
        &[
            "ls-files",
            "--others",
            "--exclude-standard",
            "--exclude=__pycache__/",
            "-z",
        ],
        env,
        false,
    )?;
    Ok(untracked.code == 0 && untracked.stdout.is_empty())
}

pub fn lv_invalidate_bytecode_git_rust(
    root: &str,
    revision: &str,
    previous: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let mut args = vec!["diff", "--name-only", "--no-renames", "-z"];
    if let Some(prev) = previous {
        args.push(prev);
    }
    args.extend([revision, "--", "*.py"]);
    let out = run_git_with_private_index(Path::new(root), &args, env, false)?;
    if out.code != 0 {
        return Err(ProjectError::os(format!(
            "cannot validate warm bytecode: {}",
            out.stderr.trim()
        )));
    }
    let py_paths: Vec<String> = out
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    lv_invalidate_bytecode(root, &py_paths);
    Ok(())
}

pub fn lv_verify_merge_prep_rust(
    top: &str,
    head: &str,
    source: &str,
    merged_root: &str,
    tree: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let resolved_tree = if let Some(t) = tree.filter(|s| !s.is_empty()) {
        t.to_owned()
    } else {
        run_git_with_private_index(Path::new(merged_root), &["write-tree"], env, false)?
            .stdout
            .trim()
            .to_owned()
    };
    let base = run_git_clean(top_p, &["merge-base", head, source], env, &[], false, true)?
        .stdout
        .trim()
        .to_owned();
    let trunk_commits: i64 = if !base.is_empty() {
        let range = format!("{base}..{head}");
        run_git_clean(top_p, &["rev-list", "--count", &range], env, &[], false, true)?
            .stdout
            .trim()
            .parse()
            .unwrap_or(0)
    } else {
        0
    };
    let diff = run_git_clean(
        top_p,
        &["diff", "--name-only", "--no-renames", "-z", head, &resolved_tree],
        env,
        &[],
        false,
        true,
    )?;
    let changed: Vec<String> = diff
        .stdout
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    Ok(json!({
        "tree": resolved_tree,
        "trunk_commits": trunk_commits,
        "changed": changed,
    }))
}

pub fn lv_present_files_rust(
    top: &str,
    head: &str,
    files: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let top_p = Path::new(top);
    let mut present = Vec::new();
    for f in files {
        let spec = format!("{head}:{f}");
        let out = run_git_clean(top_p, &["cat-file", "-e", &spec], env, &[], false, true)?;
        if out.code == 0 {
            present.push(f.clone());
        }
    }
    Ok(present)
}

pub fn lv_check_revision_prep_rust(
    top: &str,
    base: &str,
    expected_revision: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let head = run_git_clean(top_p, &["rev-parse", "--verify", "HEAD"], env, &[], false, true)?
        .stdout
        .trim()
        .to_owned();
    if head.is_empty() || expected_revision.is_some_and(|exp| head != exp) {
        return Err(ProjectError::value(
            "the candidate revision differs from the CI scope receipt",
        ));
    }
    let base_spec = format!("{base}^{{commit}}");
    let reference = run_git_clean(
        top_p,
        &["rev-parse", "--verify", "--end-of-options", &base_spec],
        env,
        &[],
        false,
        true,
    )?;
    let ref_sha = reference.stdout.trim();
    if reference.code != 0 || ref_sha.is_empty() {
        return Err(ProjectError::value(format!("invalid comparison base: {base}")));
    }
    let ancestor = run_git_clean(top_p, &["merge-base", ref_sha, &head], env, &[], false, true)?;
    let anc_sha = ancestor.stdout.trim();
    if ancestor.code != 0 || anc_sha.is_empty() {
        return Err(ProjectError::value(format!(
            "comparison base has no common history: {base}"
        )));
    }
    let tree = run_git_clean(
        top_p,
        &["rev-parse", &format!("{head}^{{tree}}")],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    if !lv_check_snapshot_rust(top, &tree, env)? {
        return Err(ProjectError::value(
            "CI verification requires a clean committed checkout",
        ));
    }
    if !top_p.join("scripts/test_select.py").is_file() {
        return Err(ProjectError::value(
            "CI verification requires a declared test selector",
        ));
    }
    Ok(json!({
        "head": head,
        "ancestor": anc_sha,
        "tree": tree,
    }))
}

pub fn lv_warm_check_reusable_rust(
    top: &str,
    warm: &str,
    head: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let warm_p = Path::new(warm);
    if !warm_p.join(".git").is_file() {
        return Ok(false);
    }
    let common = run_git_clean(
        warm_p,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        env,
        &[],
        false,
        true,
    )?;
    let expected = run_git_clean(
        Path::new(top),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        env,
        &[],
        false,
        true,
    )?;
    if common.code != 0 || common.stdout.trim() != expected.stdout.trim() {
        return Ok(false);
    }
    lv_invalidate_bytecode_git_rust(warm, head, None, env)?;
    Ok(true)
}

pub fn lv_worktree_manage_rust(
    top: &str,
    target: &str,
    revision: &str,
    action: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<()> {
    let top_p = Path::new(top);
    match action {
        "recreate_warm" => {
            let _ = run_git_clean(top_p, &["worktree", "remove", "--force", target], env, &[], false, true);
            let _ = fs::remove_dir_all(target);
            let added = run_git_clean(
                top_p,
                &["worktree", "add", "--force", "--detach", target, revision],
                env,
                &[],
                false,
                true,
            )?;
            if added.code != 0 {
                return Err(ProjectError::os(format!(
                    "git worktree add failed: {}",
                    truncate_chars(added.stderr.trim(), 400)
                )));
            }
            lv_bridge_deps(top, target)?;
            Ok(())
        }
        "add_temp" => {
            let added = run_git_clean(
                top_p,
                &["worktree", "add", "--detach", target, revision],
                env,
                &[],
                false,
                true,
            )?;
            if added.code != 0 {
                return Err(ProjectError::os(format!(
                    "git worktree add failed: {}",
                    truncate_chars(added.stderr.trim(), 400)
                )));
            }
            lv_bridge_deps(top, target)?;
            Ok(())
        }
        "remove" => {
            let _ = run_git_clean(top_p, &["worktree", "remove", "--force", target], env, &[], false, true);
            Ok(())
        }
        _ => Err(ProjectError::value(format!("unknown worktree action: {action}"))),
    }
}

pub fn lv_record_batch_prep_rust(
    top: &str,
    head: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let tree_id = run_git_clean(
        top_p,
        &["rev-parse", &format!("{head}^{{tree}}")],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    let listing = run_git_clean(
        top_p,
        &["ls-tree", "-r", "-z", "--full-tree", head],
        env,
        &[],
        false,
        true,
    )?;
    if listing.code != 0 {
        return Err(ProjectError::os(format!(
            "git ls-tree {head} failed: {}",
            truncate_chars(listing.stderr.trim(), 300)
        )));
    }
    let blobs = imp_parse_ls_tree(&listing.stdout);
    Ok(json!({ "tree_id": tree_id, "blobs": Value::Object(blobs) }))
}

pub fn lv_native_candidates_rust(
    root: &str,
    code_root: &str,
    env_test_bin: &str,
    env_bin: &str,
    which_bin: &str,
    is_nt: bool,
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let common = run_git_clean(
        Path::new(root),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        env,
        &[],
        false,
        true,
    )?
    .stdout
    .trim()
    .to_owned();
    let mut checkouts = vec![code_root.to_owned()];
    if !common.is_empty() {
        if let Some(parent) = Path::new(&common).parent() {
            checkouts.push(parent.to_string_lossy().into_owned());
        }
    }
    Ok(lv_native_engine_candidates(
        env_test_bin,
        env_bin,
        &checkouts,
        which_bin,
        is_nt,
    ))
}

// ═════════════════════════════════════════════════════════════════════════════
// 5. task_spares.py & lane_cli.py helpers
// ═════════════════════════════════════════════════════════════════════════════

pub fn ts_prepare_scan_rust(
    directory: &str,
    preparing_prefix: &str,
    spare_prefix: &str,
    head: &str,
) -> Value {
    let dir_p = Path::new(directory);
    let mut abandoned: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir_p) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(preparing_prefix) {
                abandoned.push(entry.path().to_string_lossy().into_owned());
            }
        }
    }
    abandoned.sort();
    let spares = ts_list_spares(directory, spare_prefix);
    let stale: Vec<String> = spares
        .iter()
        .filter(|s| ts_spare_head(s) != head)
        .cloned()
        .collect();
    let need_create = stale.len() == spares.len() && spares.len() <= 1;
    json!({
        "abandoned": abandoned,
        "stale": stale,
        "need_create": need_create,
    })
}

pub fn ts_recycle_precheck_rust(
    directory: &str,
    checkout: &str,
    markers: &[String],
) -> bool {
    let chk_p = Path::new(checkout);
    if !chk_p.is_dir() {
        return false;
    }
    let chk_real = fs::canonicalize(chk_p).unwrap_or_else(|_| chk_p.to_path_buf());
    let dir_real = fs::canonicalize(directory).unwrap_or_else(|_| PathBuf::from(directory));
    let Some(gp) = chk_real.parent().and_then(Path::parent) else {
        return false;
    };
    if gp != dir_real {
        return false;
    }
    let chk = ts_has_unfinished_op(checkout, markers);
    chk.get("has_admin").and_then(Value::as_bool).unwrap_or(false)
        && !chk.get("unfinished").and_then(Value::as_bool).unwrap_or(true)
}

pub fn lane_cli_resolve_use_rust(
    top: &str,
    target: &str,
    lane_parents: &[String],
    checkouts: &[Value],
) -> ProjectResult<Value> {
    let target_p = Path::new(target);
    let mut by_path: BTreeMap<PathBuf, (String, String)> = BTreeMap::new();
    let mut by_branch: HashMap<String, String> = HashMap::new();
    for item in checkouts {
        let p = item.get("path").and_then(Value::as_str).unwrap_or("");
        let b = item.get("branch").and_then(Value::as_str).unwrap_or("");
        if !p.is_empty() {
            let resolved = fs::canonicalize(p).unwrap_or_else(|_| PathBuf::from(p));
            by_path.insert(resolved, (p.to_owned(), b.to_owned()));
            if !b.is_empty() {
                by_branch.entry(b.to_owned()).or_insert_with(|| p.to_owned());
            }
        }
    }
    let is_lane = |p: &Path| -> bool {
        let real = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        real.parent()
            .map(|par| {
                let s = par.to_string_lossy();
                lane_parents.iter().any(|lp| lp == s.as_ref())
            })
            .unwrap_or(false)
    };
    if target_p.is_dir() {
        let candidate = fs::canonicalize(target_p).unwrap_or_else(|_| target_p.to_path_buf());
        if !is_lane(&candidate) {
            return Err(ProjectError::runtime(format!(
                "{} is not a lane of {top}; use `lane.py new` first",
                candidate.display()
            )));
        }
        let Some((chk, branch)) = by_path.get(&candidate) else {
            return Err(ProjectError::runtime(format!(
                "{} is not a registered lane checkout",
                candidate.display()
            )));
        };
        return Ok(json!({ "action": "bind", "checkout": chk, "branch": branch }));
    }
    if let Some(chk) = by_branch.get(target) {
        if !is_lane(Path::new(chk)) {
            return Err(ProjectError::runtime(format!(
                "{chk} is not a lane of {top}; use `lane.py new` first"
            )));
        }
        return Ok(json!({ "action": "bind", "checkout": chk, "branch": target }));
    }
    Ok(json!({ "action": "restore", "branch": target }))
}
