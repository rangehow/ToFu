//! Pure-Rust Git landing, checkout publication, and generated-integration engine
//! for Wave 14E (Phase 5 Deep Second-Pass Retirement of `branch_landing`,
//! `checkout_landing`, `generated_integration`, and `lane_cli`).
//!
//! Zero `unsafe`, zero new crates, strictly reusing existing `tofu-project`
//! pure parsers/classifiers (`landing_core`, `landing_ops_core`,
//! `landing_ops_core`, `insertion_conflicts`,
//! `workspace_meta`, `git_lanes_engine`).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use serde_json::{json, Map, Value};

use crate::error::{ProjectError, ProjectResult};
use crate::git_lanes_engine;
use crate::insertion_conflicts;
use crate::landing_core::{cl_check_staged, cl_parse_changes};
use crate::landing_ops_core::{
    bl_classify_merge_tree, bl_conflict_advice, bl_conflict_plan, cl_classify_step, cl_entry_of,
    cl_filter_plan_changes, cl_index_records, cl_read_current,
};
pub(crate) use crate::tempdir_guard::TempDirGuard;
use crate::workspace_meta::wt_worktree_with_branch;

#[path = "git_landing_publication.rs"]
pub mod publication;
#[path = "git_landing_queue.rs"]
pub mod queue;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

const IN_PROGRESS_MARKERS: &[&str] = &[
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "rebase-merge",
    "rebase-apply",
    "BISECT_LOG",
];

const APPEND_ONLY_ATTRIBUTE: &str = "tofu-append-only";

// ── Temp directory RAII guard ────────────────────────────────────────────────

// ── Helpers ──────────────────────────────────────────────────────────────────

fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn decode_b64(s: &str) -> ProjectResult<Vec<u8>> {
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| ProjectError::value(format!("invalid base64: {e}")))
}

use tofu_bytes_util::truncate_chars_str as truncate_chars;

fn landing_err(msg: impl Into<String>) -> ProjectError {
    ProjectError::runtime(format!("LANDING_ERROR:{}", msg.into()))
}

fn refused_json(reason: &str, paths: Vec<String>, advice: &str) -> Value {
    json!({
        "status": "refused",
        "reason": reason,
        "paths": paths,
        "advice": advice,
    })
}

fn replan_json() -> Value {
    json!({ "status": "replan" })
}

pub(crate) struct GitOut {
    pub(crate) code: i32,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

impl GitOut {
    pub(crate) fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub(crate) fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

pub(crate) fn cl_git(
    cwd: &Path,
    args: &[&str],
    caller_env: &HashMap<String, String>,
    extra_env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    check: bool,
) -> ProjectResult<GitOut> {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    cmd.env_clear();
    for (k, v) in caller_env {
        let up = k.to_ascii_uppercase();
        if !up.starts_with("GIT_")
            || up.starts_with("GIT_AUTHOR_")
            || up.starts_with("GIT_COMMITTER_")
        {
            cmd.env(k, v);
        }
    }
    cmd.env("LC_ALL", "C");
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    cmd.env("GIT_LITERAL_PATHSPECS", "1");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
    ]);
    cmd.args(args);
    let out = git_lanes_engine::git_output_with_input(&mut cmd, stdin_bytes)
        .map_err(|e| landing_err(format!("failed to execute git: {e}")))?;
    let code = out.status.code().unwrap_or(1);
    let go = GitOut {
        code,
        stdout: out.stdout,
        stderr: out.stderr,
    };
    if check && code != 0 {
        let sub = args.first().copied().unwrap_or("git");
        let err = go.stderr_str();
        let trimmed = err.trim();
        let detail = truncate_chars(trimmed, 800);
        return Err(landing_err(format!("git {sub} failed: {detail}")));
    }
    Ok(go)
}

pub(crate) fn cl_rev(
    top: &Path,
    revision: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let spec = format!("{revision}^{{commit}}");
    Ok(cl_git(
        top,
        &["rev-parse", "--verify", "--quiet", &spec],
        env,
        &[],
        None,
        false,
    )?
    .stdout_str()
    .trim()
    .to_owned())
}

fn cl_git_paths(
    top: &Path,
    names: &[&str],
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<PathBuf>> {
    let mut args = Vec::with_capacity(1 + names.len() * 2);
    args.push("rev-parse");
    for name in names {
        args.push("--git-path");
        args.push(name);
    }
    let out = cl_git(top, &args, env, &[], None, true)?.stdout_str();
    Ok(out.lines().map(|line| top.join(line)).collect())
}

fn cl_operations_in_progress(
    top: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let paths = cl_git_paths(top, IN_PROGRESS_MARKERS, env)?;
    let mut busy = Vec::new();
    for (name, path) in IN_PROGRESS_MARKERS.iter().zip(paths.iter()) {
        if path.exists() {
            busy.push((*name).to_owned());
        }
    }
    Ok(busy)
}

pub(crate) fn bl_is_ancestor(
    top: &Path,
    ancestor: &str,
    descendant: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    let out = cl_git(
        top,
        &["merge-base", "--is-ancestor", ancestor, descendant],
        env,
        &[],
        None,
        false,
    )?;
    if out.code != 0 && out.code != 1 {
        let err = out.stderr_str();
        return Err(landing_err(format!(
            "git merge-base failed: {}",
            truncate_chars(err.trim(), 800)
        )));
    }
    Ok(out.code == 0)
}

pub(crate) fn bl_common_dir(start: &Path, env: &HashMap<String, String>) -> ProjectResult<PathBuf> {
    let raw = cl_git(
        start,
        &["rev-parse", "--git-common-dir"],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    let joined = start.join(raw.trim());
    Ok(fs::canonicalize(&joined).unwrap_or(joined))
}

fn bl_all_generated(
    top: &Path,
    paths: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    let mut args = vec!["check-attr", "-z", "--cached", "linguist-generated", "--"];
    for p in paths {
        args.push(p.as_str());
    }
    let out = cl_git(top, &args, env, &[], None, true)?.stdout_str();
    let fields: Vec<&str> = out.split('\0').collect();
    let values: Vec<&str> = fields.iter().skip(2).step_by(3).copied().collect();
    Ok(values.len() == paths.len() && values.iter().all(|v| *v == "true" || *v == "set"))
}

// ═════════════════════════════════════════════════════════════════════════════
// 1. Generated Integration pure-Rust registry & matchers
// ═════════════════════════════════════════════════════════════════════════════

const VITE_GRAPH_ROOT: &str = "static/vite";

const GENERATORS: &[(&str, &[&str])] = &[
    (
        "i18n",
        &[
            "scripts/gen_i18n_contract.mjs",
            "scripts/i18n_html_templates.mjs",
        ],
    ),
    (
        "runtime",
        &[
            "scripts/compose_frontend_runtime.mjs",
            "scripts/runtime_action_analysis.mjs",
        ],
    ),
    (
        "styles",
        &[
            "scripts/compose_frontend_styles.mjs",
            "scripts/style_token_policy.mjs",
        ],
    ),
];

const INPUT_ROOTS: &[(&str, &[&str])] = &[
    (
        "i18n",
        &[
            "frontend/src/i18n/languages.json",
            "frontend/src/i18n/locales",
            "index.html",
        ],
    ),
    (
        "runtime",
        &["frontend/src", "index.html", "static/settings_panels"],
    ),
    ("styles", &["frontend/src"]),
];

const OUTPUT_PATTERNS: &[(&str, &[&str])] = &[
    (
        "i18n",
        &[
            "frontend/src/i18n/contract.generated.ts",
            "frontend/src/i18n/languages.generated.ts",
            "frontend/src/i18n/generated/*.generated.json",
            "frontend/src/i18n/generated/*.generated.*.json",
        ],
    ),
    (
        "runtime",
        &[
            "frontend/src/runtime/app-runtime.js",
            "frontend/src/runtime/*.generated.js",
            "frontend/src/runtime/*.generated.d.ts",
        ],
    ),
    (
        "styles",
        &["static/styles.css", "frontend/src/styles/*/*.generated.css"],
    ),
];

fn fnmatchcase_simple(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_p: Option<usize> = None;
    let mut star_t: usize = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_family(path: &str, registry: &[(&'static str, &[&'static str])]) -> Option<&'static str> {
    let slashes = path.bytes().filter(|&b| b == b'/').count();
    for (family, patterns) in registry {
        if patterns.iter().any(|pat| {
            pat.bytes().filter(|&b| b == b'/').count() == slashes && fnmatchcase_simple(path, pat)
        }) {
            return Some(*family);
        }
    }
    None
}

pub fn gi_output_family(path: &str) -> Option<&'static str> {
    match_family(path, OUTPUT_PATTERNS)
}

pub fn gi_vite_graph_path(path: &str) -> bool {
    path == VITE_GRAPH_ROOT
        || (path.starts_with(VITE_GRAPH_ROOT)
            && path.as_bytes().get(VITE_GRAPH_ROOT.len()) == Some(&b'/'))
}

fn gi_scripts(family: &str) -> Option<&'static [&'static str]> {
    GENERATORS
        .iter()
        .find(|(k, _)| *k == family)
        .map(|(_, v)| *v)
}

fn gi_patterns(family: &str) -> Option<&'static [&'static str]> {
    OUTPUT_PATTERNS
        .iter()
        .find(|(k, _)| *k == family)
        .map(|(_, v)| *v)
}

fn gi_input_roots(family: &str) -> Option<&'static [&'static str]> {
    INPUT_ROOTS
        .iter()
        .find(|(k, _)| *k == family)
        .map(|(_, v)| *v)
}

pub fn gi_affected_families(paths: &[String]) -> Vec<String> {
    let mut selected = BTreeSet::new();
    for path in paths {
        if let Some(fam) = gi_output_family(path) {
            selected.insert(fam.to_owned());
        }
        for (name, scripts) in GENERATORS {
            if scripts.contains(&path.as_str()) {
                selected.insert((*name).to_owned());
            }
        }
        if path == "frontend/src/i18n/languages.json"
            || path.starts_with("frontend/src/i18n/locales/")
        {
            selected.insert("i18n".to_owned());
        }
        if path.starts_with("frontend/src/runtime/sections/") {
            selected.insert("runtime".to_owned());
        }
        if path.starts_with("frontend/src/styles/") {
            selected.insert("styles".to_owned());
        }
    }
    selected.into_iter().collect()
}

pub fn gi_family_roots(families: &[String]) -> ProjectResult<Vec<String>> {
    let mut roots = BTreeSet::new();
    for family in families {
        let scripts = gi_scripts(family)
            .ok_or_else(|| ProjectError::key(format!("unknown generated family: {family}")))?;
        let inputs = gi_input_roots(family)
            .ok_or_else(|| ProjectError::key(format!("unknown generated family: {family}")))?;
        let patterns = gi_patterns(family)
            .ok_or_else(|| ProjectError::key(format!("unknown generated family: {family}")))?;
        for s in scripts {
            roots.insert((*s).to_owned());
        }
        for i in inputs {
            roots.insert((*i).to_owned());
        }
        for pat in patterns {
            if let Some((prefix, _)) = pat.split_once('*') {
                roots.insert(prefix.trim_end_matches('/').to_owned());
            } else {
                roots.insert((*pat).to_owned());
            }
        }
    }
    Ok(roots.into_iter().collect())
}

pub fn gi_command(family: &str, check: bool, _python_exe: &str) -> ProjectResult<Vec<String>> {
    let scripts = gi_scripts(family)
        .ok_or_else(|| ProjectError::key(format!("unknown generated family: {family}")))?;
    let script = scripts[0];
    Ok(vec![
        "node".to_owned(),
        script.to_owned(),
        if check { "--check" } else { "--write" }.to_owned(),
    ])
}

// ═════════════════════════════════════════════════════════════════════════════
// 2. Pure-Rust Insertion Conflict Resolver (for branch_landing private index)
// ═════════════════════════════════════════════════════════════════════════════

fn resolve_insertion_conflicts_rust(
    cwd: &Path,
    paths: &[String],
    index_file: &str,
    caller_env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let extra = [("GIT_INDEX_FILE", index_file)];
    let mut attr_args = vec!["check-attr", "--cached", "-z", APPEND_ONLY_ATTRIBUTE, "--"];
    for p in paths {
        attr_args.push(p.as_str());
    }
    let attr_out = cl_git(cwd, &attr_args, caller_env, &extra, None, false)?;
    let append_only: HashSet<String> =
        insertion_conflicts::parse_check_attr_append_only(paths, &attr_out.stdout, attr_out.code)
            .into_iter()
            .collect();

    let mut remaining = Vec::new();
    for path in paths {
        let is_ao = append_only.contains(path);
        let cause = resolve_one_insertion_conflict_rust(cwd, path, is_ao, &extra, caller_env)?;
        if !cause.is_empty() {
            remaining.push(path.clone());
        }
    }
    Ok(remaining)
}

fn resolve_one_insertion_conflict_rust(
    cwd: &Path,
    path: &str,
    append_only: bool,
    extra: &[(&str, &str)],
    caller_env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let ls_out = cl_git(
        cwd,
        &["ls-files", "-u", "-z", "--", path],
        caller_env,
        extra,
        None,
        false,
    )?;
    let mut stages = insertion_conflicts::parse_stages(path, &ls_out.stdout);
    if append_only
        && !stages.contains_key(&1)
        && stages.contains_key(&2)
        && stages.contains_key(&3)
        && stages[&2].0 == stages[&3].0
    {
        let m = stages[&2].0.clone();
        stages.insert(1, (m, String::new()));
    }
    if !(stages.len() == 3
        && stages.contains_key(&1)
        && stages.contains_key(&2)
        && stages.contains_key(&3))
    {
        return Ok(insertion_conflicts::stage_cause(&stages).to_owned());
    }
    let Some(mode) = insertion_conflicts::resolve_mode(&stages) else {
        return Ok("file mode or type changed on both sides".to_owned());
    };
    let mut blobs: Vec<Vec<u8>> = Vec::with_capacity(3);
    for stage in [2u32, 1u32, 3u32] {
        let oid = &stages[&stage].1;
        if oid.is_empty() {
            blobs.push(Vec::new());
            continue;
        }
        let read = cl_git(
            cwd,
            &["cat-file", "blob", oid],
            caller_env,
            extra,
            None,
            false,
        )?;
        if read.code != 0 {
            return Ok("a conflicting version is unreadable".to_owned());
        }
        blobs.push(read.stdout);
    }
    if blobs.iter().any(|b| b.contains(&0)) {
        return Ok("binary content changed on both sides".to_owned());
    }
    let mut content: Option<Vec<u8>> = None;
    if append_only {
        content = insertion_conflicts::resolve_appended(&blobs[0], &blobs[1], &blobs[2]);
    }
    let tmp = TempDirGuard::new("tofu-insertion-merge-")?;
    if content.is_none() {
        if stages[&1].1.is_empty() {
            return Ok("both sides created the file".to_owned());
        }
        let slices: Vec<&[u8]> = blobs.iter().map(Vec::as_slice).collect();
        let size = insertion_conflicts::marker_size(&slices);
        let p_ours = tmp.path().join("ours");
        let p_base = tmp.path().join("base");
        let p_theirs = tmp.path().join("theirs");
        fs::write(&p_ours, &blobs[0])?;
        fs::write(&p_base, &blobs[1])?;
        fs::write(&p_theirs, &blobs[2])?;
        let marker_arg = format!("--marker-size={size}");
        let s_ours = p_ours.to_string_lossy().into_owned();
        let s_base = p_base.to_string_lossy().into_owned();
        let s_theirs = p_theirs.to_string_lossy().into_owned();
        let merged = cl_git(
            cwd,
            &[
                "merge-file",
                "-p",
                "--diff3",
                &marker_arg,
                "-L",
                "ours",
                "-L",
                "base",
                "-L",
                "theirs",
                &s_ours,
                &s_base,
                &s_theirs,
            ],
            caller_env,
            extra,
            None,
            false,
        )?;
        if merged.code < 0 || merged.code >= 128 {
            return Ok("git merge-file failed".to_owned());
        }
        if merged.code == 0 {
            content = Some(merged.stdout);
        } else {
            let (resolved, cause) =
                insertion_conflicts::merge_hunks(&merged.stdout, size, &blobs[1]);
            let Some(bytes) = resolved else {
                return Ok(cause);
            };
            content = Some(bytes);
        }
    }
    let resolved_path = tmp.path().join("resolved");
    fs::write(&resolved_path, content.as_deref().unwrap_or(&[]))?;
    let s_res = resolved_path.to_string_lossy().into_owned();
    let written = cl_git(
        cwd,
        &["hash-object", "-w", "--no-filters", "--", &s_res],
        caller_env,
        extra,
        None,
        false,
    )?;
    if written.code != 0 {
        return Ok("the resolution could not be written".to_owned());
    }
    let oid = written.stdout_str().trim().to_owned();
    let cacheinfo = format!("{mode},{oid},{path}");
    let staged = cl_git(
        cwd,
        &["update-index", "--cacheinfo", &cacheinfo],
        caller_env,
        extra,
        None,
        false,
    )?;
    if staged.code != 0 {
        return Ok("the resolution could not be staged".to_owned());
    }
    Ok(String::new())
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. Checkout Landing pure-Rust Git Engine (`w14e_cl_*`)
// ═════════════════════════════════════════════════════════════════════════════

fn cl_untracked_rust(
    top: &Path,
    roots: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let mut args = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    for r in roots {
        args.push(r.as_str());
    }
    let out = cl_git(top, &args, env, &[], None, true)?.stdout_str();
    let mut res: Vec<String> = out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    res.sort();
    res.dedup();
    Ok(res)
}

fn cl_smudged_rust(
    top: &Path,
    path: &str,
    mode: &str,
    oid: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<u8>> {
    if mode == "120000" {
        Ok(cl_git(top, &["cat-file", "blob", oid], env, &[], None, true)?.stdout)
    } else {
        let path_arg = format!("--path={path}");
        Ok(cl_git(
            top,
            &["cat-file", "--filters", &path_arg, oid],
            env,
            &[],
            None,
            true,
        )?
        .stdout)
    }
}

/// Check whether repository-level `core.autocrlf` / `core.eol` can rewrite
/// blob bytes during checkout smudge. On Unix, unset/`false`/`input` for
/// `core.autocrlf` and unset/`lf`/`native` for `core.eol` perform no smudge
/// EOL conversion.
fn cl_repo_config_forces_smudge(top: &Path, env: &HashMap<String, String>) -> bool {
    let Ok(out) = cl_git(
        top,
        &["config", "--get-regexp", r"^core\.(autocrlf|eol)$"],
        env,
        &[],
        None,
        false,
    ) else {
        return true;
    };
    if out.code == 1 && out.stderr.is_empty() {
        return false;
    }
    if out.code != 0 {
        return true;
    }
    for line in out.stdout_str().lines() {
        let mut parts = line.splitn(2, ' ');
        let key = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let val = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        match key.as_str() {
            "core.autocrlf" if !matches!(val.as_str(), "" | "false" | "input") => return true,
            "core.eol" if !matches!(val.as_str(), "" | "lf" | "native") => return true,
            _ => {}
        }
    }
    false
}

/// Identify regular-file paths that require Git smudge filtering via one
/// batched `git check-attr -z` call (independent of repo-level `core.autocrlf` /
/// `core.eol`). Any path with an active `filter`, `ident`,
/// `working-tree-encoding`, or non-`lf` `eol` attribute (or omitted from output)
/// falls back to `git cat-file --filters`.
fn cl_check_attr_filtered(
    top: &Path,
    unique: &[&str],
    env: &HashMap<String, String>,
) -> HashSet<String> {
    if unique.is_empty() {
        return HashSet::new();
    }
    let mut stdin_buf = Vec::new();
    for p in unique {
        stdin_buf.extend_from_slice(p.as_bytes());
        stdin_buf.push(0);
    }
    let Ok(out) = cl_git(
        top,
        &[
            "check-attr",
            "-z",
            "filter",
            "ident",
            "eol",
            "working-tree-encoding",
            "--stdin",
        ],
        env,
        &[],
        Some(&stdin_buf),
        false,
    ) else {
        return unique.iter().map(|s| (*s).to_owned()).collect();
    };
    if out.code != 0 {
        return unique.iter().map(|s| (*s).to_owned()).collect();
    }
    let Ok(text) = std::str::from_utf8(&out.stdout) else {
        return unique.iter().map(|s| (*s).to_owned()).collect();
    };
    let mut fields = text.split('\0');
    let mut observed: HashMap<&str, usize> = HashMap::with_capacity(unique.len());
    let mut filtered: HashSet<String> = HashSet::new();
    while let (Some(path), Some(attr), Some(info)) = (fields.next(), fields.next(), fields.next()) {
        if path.is_empty() {
            break;
        }
        *observed.entry(path).or_insert(0) += 1;
        let active = match attr {
            "eol" => !matches!(info, "unspecified" | "unset" | "lf"),
            _ => !matches!(info, "unspecified" | "unset"),
        };
        if active {
            filtered.insert(path.to_owned());
        }
    }
    for &p in unique {
        if observed.get(p).copied().unwrap_or(0) != 4 {
            filtered.insert(p.to_owned());
        }
    }
    filtered
}

/// Fetch raw blob bytes for a deduplicated list of OIDs in one
/// `git cat-file --batch` invocation without UTF-8 or base64 round-trips.
fn cl_cat_file_batch_raw(
    top: &Path,
    oids: &[&str],
    env: &HashMap<String, String>,
) -> ProjectResult<HashMap<String, Vec<u8>>> {
    let mut unique: Vec<&str> = Vec::with_capacity(oids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(oids.len());
    for &oid in oids {
        if seen.insert(oid) {
            unique.push(oid);
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let mut stdin_buf = String::new();
    for oid in &unique {
        stdin_buf.push_str(oid);
        stdin_buf.push('\n');
    }
    let raw = cl_git(
        top,
        &["cat-file", "--batch"],
        env,
        &[],
        Some(stdin_buf.as_bytes()),
        true,
    )?
    .stdout;
    let blobs = parse_blob_batch(&raw, &unique)?;
    Ok(unique
        .into_iter()
        .zip(blobs)
        .map(|(oid, bytes)| (oid.to_owned(), bytes.to_vec()))
        .collect())
}

/// Decode ordered, binary-safe Git cat-file --batch replies. Validate every
/// boundary and object before a publisher or rewind can touch the checkout.
pub fn parse_blob_batch<'a>(raw: &'a [u8], oids: &[&str]) -> ProjectResult<Vec<&'a [u8]>> {
    let mut out = Vec::with_capacity(oids.len());
    let mut cursor = 0usize;
    for &oid in oids {
        let Some(rel_nl) = raw[cursor..].iter().position(|&b| b == b'\n') else {
            return Err(landing_err(format!(
                "git cat-file --batch ended before header for {oid}"
            )));
        };
        let header = std::str::from_utf8(&raw[cursor..cursor + rel_nl])
            .map_err(|_| landing_err("git cat-file --batch header is not UTF-8"))?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 3 || parts[0] != oid || parts[1] != "blob" {
            return Err(landing_err(format!(
                "git cat-file --batch returned unexpected entry for {oid}: {header}"
            )));
        }
        let size: usize = parts[2]
            .parse()
            .map_err(|_| landing_err(format!("invalid blob size in cat-file header: {header}")))?;
        let data_start = cursor + rel_nl + 1;
        let data_end = data_start
            .checked_add(size)
            .ok_or_else(|| landing_err("blob size overflow in cat-file --batch"))?;
        if raw.get(data_end) != Some(&b'\n') {
            return Err(landing_err(format!(
                "git cat-file --batch payload truncated for {oid}"
            )));
        }
        out.push(&raw[data_start..data_end]);
        cursor = data_end + 1;
    }
    if cursor != raw.len() {
        return Err(landing_err("git cat-file --batch returned extra data"));
    }
    Ok(out)
}

/// Fetch smudged bytes for many `(path, mode, oid)` entries while minimizing
/// Git subprocess forks: symlinks and unfiltered files are retrieved in ONE
/// `git cat-file --batch` call; only paths with active smudge attributes run
/// `git cat-file --filters` (in parallel when there are several).
fn cl_smudge_entries_rust(
    top: &Path,
    items: &[(&str, &str, &str)],
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<Vec<u8>>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    if items.len() == 1 {
        let (path, mode, oid) = items[0];
        return Ok(vec![cl_smudged_rust(top, path, mode, oid, env)?]);
    }
    let mut unique_regular: Vec<&str> = Vec::with_capacity(items.len());
    let mut seen_regular: HashSet<&str> = HashSet::with_capacity(items.len());
    let mut all_oids: Vec<&str> = Vec::with_capacity(items.len());
    for &(path, mode, oid) in items {
        all_oids.push(oid);
        if mode != "120000" && seen_regular.insert(path) {
            unique_regular.push(path);
        }
    }
    let (filtered_paths, raw_map) = if unique_regular.is_empty() {
        (HashSet::new(), cl_cat_file_batch_raw(top, &all_oids, env)?)
    } else {
        let (config_forces, attr_filtered, raw_res) = std::thread::scope(|scope| {
            let h_cfg = scope.spawn(|| cl_repo_config_forces_smudge(top, env));
            let h_attr = scope.spawn(|| cl_check_attr_filtered(top, &unique_regular, env));
            let h_raw = scope.spawn(|| cl_cat_file_batch_raw(top, &all_oids, env));
            (
                h_cfg.join().unwrap_or(true),
                h_attr
                    .join()
                    .unwrap_or_else(|_| unique_regular.iter().map(|s| (*s).to_owned()).collect()),
                h_raw
                    .join()
                    .unwrap_or_else(|_| Err(landing_err("cat-file worker panicked"))),
            )
        });
        let filtered = if config_forces {
            unique_regular.into_iter().map(str::to_owned).collect()
        } else {
            attr_filtered
        };
        (filtered, raw_res?)
    };
    let mut filtered_indices: Vec<usize> = Vec::new();
    for (idx, (path, mode, _)) in items.iter().enumerate() {
        if *mode != "120000" && filtered_paths.contains(*path) {
            filtered_indices.push(idx);
        }
    }
    let mut filtered_results: HashMap<usize, Vec<u8>> =
        HashMap::with_capacity(filtered_indices.len());
    if filtered_indices.len() == 1 {
        let idx = filtered_indices[0];
        let (path, mode, oid) = items[idx];
        filtered_results.insert(idx, cl_smudged_rust(top, path, mode, oid, env)?);
    } else if !filtered_indices.is_empty() {
        let results: Vec<(usize, ProjectResult<Vec<u8>>)> = std::thread::scope(|scope| {
            let handles: Vec<_> = filtered_indices
                .iter()
                .map(|&idx| {
                    let (path, mode, oid) = items[idx];
                    scope.spawn(move || (idx, cl_smudged_rust(top, path, mode, oid, env)))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| (0, Err(landing_err("smudge worker panicked"))))
                })
                .collect()
        });
        for (idx, res) in results {
            filtered_results.insert(idx, res?);
        }
    }
    let mut output = Vec::with_capacity(items.len());
    for (idx, (_, _, oid)) in items.iter().enumerate() {
        if let Some(bytes) = filtered_results.remove(&idx) {
            output.push(bytes);
        } else if let Some(bytes) = raw_map.get(*oid) {
            output.push(bytes.clone());
        } else {
            return Err(landing_err(format!("missing batched blob for {oid}")));
        }
    }
    Ok(output)
}

const LOCAL_TEXT_OVERLAP: &str =
    "the branch and uncommitted edits in the checkout change the same lines";

fn cl_merge_file_bytes_rust(
    top: &Path,
    current_data: &[u8],
    base_bytes: &[u8],
    landed_bytes: &[u8],
    env: &HashMap<String, String>,
) -> ProjectResult<(Option<Vec<u8>>, String)> {
    let tmp = TempDirGuard::new("git-land-file-")?;
    let p_chk = tmp.path().join("checkout");
    let p_base = tmp.path().join("base");
    let p_land = tmp.path().join("landed");
    fs::write(&p_chk, current_data)?;
    fs::write(&p_base, base_bytes)?;
    fs::write(&p_land, landed_bytes)?;
    let s_chk = p_chk.to_string_lossy().into_owned();
    let s_base = p_base.to_string_lossy().into_owned();
    let s_land = p_land.to_string_lossy().into_owned();
    let merged = cl_git(
        top,
        &[
            "merge-file",
            "-p",
            "-L",
            "checkout",
            "-L",
            "base",
            "-L",
            "landed",
            &s_chk,
            &s_base,
            &s_land,
        ],
        env,
        &[],
        None,
        false,
    )?;
    if merged.code == 0 {
        Ok((Some(merged.stdout), String::new()))
    } else if merged.code > 0 && merged.code < 128 {
        Ok((None, LOCAL_TEXT_OVERLAP.to_owned()))
    } else {
        Ok((
            None,
            "uncommitted edits in the checkout cannot be merged (binary content?)".to_owned(),
        ))
    }
}

pub fn cl_plan_steps_rust(
    top: &str,
    head: &str,
    plan_tree: &str,
    file_mode: bool,
    families: &[String],
    observed: &Map<String, Value>,
    precomputed_changes: Option<&[Value]>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let changes_owned: Vec<Value>;
    let changes: &[Value] = if let Some(c) = precomputed_changes {
        c
    } else {
        let diff_out = cl_git(
            top_p,
            &[
                "diff",
                "--raw",
                "-z",
                "--no-renames",
                "--no-abbrev",
                "--no-ext-diff",
                head,
                plan_tree,
            ],
            env,
            &[],
            None,
            true,
        )?
        .stdout_str();
        changes_owned = cl_parse_changes(&diff_out);
        &changes_owned
    };
    let filtered = cl_filter_plan_changes(changes);
    let mut refusals: Vec<(String, String)> = Vec::new();
    if let Some(arr) = filtered.get("refusals").and_then(Value::as_array) {
        for r in arr {
            if let Some(pair) = r.as_array() {
                if pair.len() == 2 {
                    refusals.push((
                        pair[0].as_str().unwrap_or("").to_owned(),
                        pair[1].as_str().unwrap_or("").to_owned(),
                    ));
                }
            }
        }
    }
    struct StepWork {
        path: String,
        old: Option<(String, String)>,
        new: Option<(String, String)>,
        current: Value,
        action: String,
        data_b64: String,
        executable: bool,
        carried: bool,
        disposed: String,
    }
    let kept = filtered
        .get("kept")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut steps: Vec<StepWork> = Vec::with_capacity(kept.len());
    let mut parsed_rows: Vec<(String, Option<(String, String)>, Option<(String, String)>)> =
        Vec::with_capacity(kept.len());
    for row in kept {
        let Some(arr) = row.as_array() else { continue };
        if arr.len() != 3 {
            continue;
        }
        let path = arr[0].as_str().unwrap_or("").to_owned();
        let parse_entry = |v: &Value| -> Option<(String, String)> {
            let obj = v.as_object()?;
            Some((
                obj.get("mode")?.as_str()?.to_owned(),
                obj.get("oid")?.as_str()?.to_owned(),
            ))
        };
        let old = parse_entry(&arr[1]);
        let new = parse_entry(&arr[2]);
        parsed_rows.push((path, old, new));
    }
    let current_values: Vec<Value> = if parsed_rows.len() <= 1 {
        let mut out = Vec::with_capacity(parsed_rows.len());
        for (path, _, _) in &parsed_rows {
            let current = if let Some(obs) = observed.get(path) {
                obs.clone()
            } else {
                cl_read_current(top, path, true)?
            };
            out.push(current);
        }
        out
    } else {
        let workers = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
            .min(parsed_rows.len());
        let chunk_size = parsed_rows.len().div_ceil(workers);
        let parts: Vec<ProjectResult<Vec<Value>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = parsed_rows
                .chunks(chunk_size)
                .map(|chunk| {
                    scope.spawn(move || -> ProjectResult<Vec<Value>> {
                        let mut local = Vec::with_capacity(chunk.len());
                        for (path, _, _) in chunk {
                            let current = if let Some(obs) = observed.get(path) {
                                obs.clone()
                            } else {
                                cl_read_current(top, path, true)?
                            };
                            local.push(current);
                        }
                        Ok(local)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .unwrap_or_else(|_| Err(landing_err("plan read worker panicked")))
                })
                .collect()
        });
        let mut out = Vec::with_capacity(parsed_rows.len());
        for part in parts {
            out.extend(part?);
        }
        out
    };
    let mut file_paths_to_hash: Vec<String> = Vec::new();
    for ((path, old, new), current) in parsed_rows.into_iter().zip(current_values) {
        if current.get("kind").and_then(Value::as_str) == Some("file") {
            file_paths_to_hash.push(path.clone());
        }
        steps.push(StepWork {
            path,
            old,
            new,
            current,
            action: "keep".to_owned(),
            data_b64: String::new(),
            executable: false,
            carried: false,
            disposed: String::new(),
        });
    }
    let mut hashed: HashMap<String, String> = HashMap::new();
    if !file_paths_to_hash.is_empty() {
        let mut stdin_buf = String::new();
        for p in &file_paths_to_hash {
            stdin_buf.push_str(p);
            stdin_buf.push('\n');
        }
        let out = cl_git(
            top_p,
            &["hash-object", "--stdin-paths"],
            env,
            &[],
            Some(stdin_buf.as_bytes()),
            true,
        )?
        .stdout_str();
        let oids: Vec<&str> = out.split_whitespace().collect();
        if oids.len() != file_paths_to_hash.len() {
            return Err(landing_err("git hash-object returned an incomplete answer"));
        }
        for (p, oid) in file_paths_to_hash.iter().zip(oids) {
            hashed.insert(p.clone(), oid.to_owned());
        }
    }
    let use_sha256 = head.len() != 40;
    let fam_set: HashSet<&str> = families.iter().map(String::as_str).collect();
    let mut deleted: HashSet<String> = HashSet::new();
    let mut blocked_indices: Vec<usize> = Vec::new();

    struct PendingWrite {
        step_idx: usize,
        smudge_idx: usize,
    }
    struct PendingMerge {
        step_idx: usize,
        base_smudge_idx: usize,
        new_smudge_idx: usize,
        current_bytes: Vec<u8>,
        executable: bool,
    }
    let mut smudge_requests: Vec<(String, String, String)> = Vec::new();
    let mut pending_writes: Vec<PendingWrite> = Vec::new();
    let mut pending_merges: Vec<PendingMerge> = Vec::new();

    let mut classify_one =
        |step_idx: usize, step: &mut StepWork, cur_entry: Option<Value>| -> ProjectResult<String> {
            let old_pair = step.old.as_ref().map(|(m, o)| (m.as_str(), o.as_str()));
            let new_pair = step.new.as_ref().map(|(m, o)| (m.as_str(), o.as_str()));
            let cur_pair = cur_entry.as_ref().and_then(|v| {
                let obj = v.as_object()?;
                Some((obj.get("mode")?.as_str()?, obj.get("oid")?.as_str()?))
            });
            let is_vite = gi_vite_graph_path(&step.path);
            let res = cl_classify_step(old_pair, new_pair, cur_pair, is_vite);
            let dec = res.get("decision").and_then(Value::as_str).unwrap_or("");
            match dec {
                "keep" => Ok(String::new()),
                "delete" => {
                    step.action = "delete".to_owned();
                    Ok(String::new())
                }
                "write_smudged" => {
                    step.action = "write".to_owned();
                    step.executable = res
                        .get("executable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if let Some((nm, no)) = step.new.as_ref() {
                        let smudge_idx = smudge_requests.len();
                        smudge_requests.push((step.path.clone(), nm.clone(), no.clone()));
                        pending_writes.push(PendingWrite {
                            step_idx,
                            smudge_idx,
                        });
                    }
                    Ok(String::new())
                }
                "vite_delete" | "vite_write" => {
                    let is_del = dec == "vite_delete";
                    step.action = if is_del { "delete" } else { "write" }.to_owned();
                    if is_del {
                        step.data_b64.clear();
                    } else if let Some((nm, no)) = step.new.as_ref() {
                        let smudge_idx = smudge_requests.len();
                        smudge_requests.push((step.path.clone(), nm.clone(), no.clone()));
                        pending_writes.push(PendingWrite {
                            step_idx,
                            smudge_idx,
                        });
                    }
                    step.executable = res
                        .get("executable")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    step.carried = false;
                    step.disposed = res
                        .get("disposed")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    Ok(String::new())
                }
                "need_merge" => {
                    let cur_b64 = step
                        .current
                        .get("data_b64")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let cur_bytes = if cur_b64.is_empty() {
                        Vec::new()
                    } else {
                        decode_b64(cur_b64)?
                    };
                    let (om, oo) = step
                        .old
                        .as_ref()
                        .ok_or_else(|| landing_err("merge requested without old entry"))?;
                    let (nm, no) = step
                        .new
                        .as_ref()
                        .ok_or_else(|| landing_err("merge requested without new entry"))?;
                    let base_smudge_idx = smudge_requests.len();
                    smudge_requests.push((step.path.clone(), om.clone(), oo.clone()));
                    let new_smudge_idx = smudge_requests.len();
                    smudge_requests.push((step.path.clone(), nm.clone(), no.clone()));
                    pending_merges.push(PendingMerge {
                        step_idx,
                        base_smudge_idx,
                        new_smudge_idx,
                        current_bytes: cur_bytes,
                        executable: res
                            .get("executable")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    });
                    Ok(String::new())
                }
                _ => Ok(res
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()),
            }
        };

    for (idx, step) in steps.iter_mut().enumerate() {
        let kind = step
            .current
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if matches!(kind.as_str(), "dir" | "other") {
            refusals.push((
                step.path.clone(),
                "a directory or special file is in the way".to_owned(),
            ));
            continue;
        }
        if kind == "blocked" {
            blocked_indices.push(idx);
            continue;
        }
        if let Some(fam) = gi_output_family(&step.path) {
            if fam_set.contains(fam) {
                continue;
            }
        }
        let data_b64 = if kind == "link" {
            step.current
                .get("data_b64")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        } else {
            String::new()
        };
        let executable = step
            .current
            .get("executable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let oid = hashed.get(&step.path).map(String::as_str).unwrap_or("");
        let cur_entry = cl_entry_of(
            &kind,
            &data_b64,
            executable,
            oid,
            file_mode,
            step.old.as_ref().map(|(m, _)| m.as_str()),
            step.new.as_ref().map(|(m, _)| m.as_str()),
            use_sha256,
        )?;
        let refusal = classify_one(idx, step, cur_entry)?;
        if !refusal.is_empty() {
            refusals.push((step.path.clone(), refusal));
        } else if step.action == "delete" {
            deleted.insert(step.path.clone());
        }
    }

    for idx in blocked_indices {
        let blocker = steps[idx]
            .current
            .get("blocker")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !deleted.contains(&blocker) {
            refusals.push((steps[idx].path.clone(), format!("{blocker} is in the way")));
            continue;
        }
        let refusal = classify_one(idx, &mut steps[idx], None)?;
        if !refusal.is_empty() {
            refusals.push((steps[idx].path.clone(), refusal));
        }
    }

    if !smudge_requests.is_empty() {
        let borrowed: Vec<(&str, &str, &str)> = smudge_requests
            .iter()
            .map(|(p, m, o)| (p.as_str(), m.as_str(), o.as_str()))
            .collect();
        let smudged = cl_smudge_entries_rust(top_p, &borrowed, env)?;
        for pw in pending_writes {
            steps[pw.step_idx].data_b64 = encode_b64(&smudged[pw.smudge_idx]);
        }
        if pending_merges.len() == 1 {
            let pm = &pending_merges[0];
            let (merged, reason) = cl_merge_file_bytes_rust(
                top_p,
                &pm.current_bytes,
                &smudged[pm.base_smudge_idx],
                &smudged[pm.new_smudge_idx],
                env,
            )?;
            if let Some(bytes) = merged {
                let step = &mut steps[pm.step_idx];
                step.action = "write".to_owned();
                step.data_b64 = encode_b64(&bytes);
                step.carried = true;
                step.executable = pm.executable;
            } else if !reason.is_empty() {
                refusals.push((steps[pm.step_idx].path.clone(), reason));
            }
        } else if !pending_merges.is_empty() {
            let merge_results: Vec<ProjectResult<(Option<Vec<u8>>, String)>> =
                std::thread::scope(|scope| {
                    let handles: Vec<_> = pending_merges
                        .iter()
                        .map(|pm| {
                            let cur = pm.current_bytes.as_slice();
                            let base = smudged[pm.base_smudge_idx].as_slice();
                            let new_b = smudged[pm.new_smudge_idx].as_slice();
                            scope.spawn(move || {
                                cl_merge_file_bytes_rust(top_p, cur, base, new_b, env)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join()
                                .unwrap_or_else(|_| Err(landing_err("merge-file worker panicked")))
                        })
                        .collect()
                });
            for (pm, result) in pending_merges.iter().zip(merge_results) {
                let (merged, reason) = result?;
                if let Some(bytes) = merged {
                    let step = &mut steps[pm.step_idx];
                    step.action = "write".to_owned();
                    step.data_b64 = encode_b64(&bytes);
                    step.carried = true;
                    step.executable = pm.executable;
                } else if !reason.is_empty() {
                    refusals.push((steps[pm.step_idx].path.clone(), reason));
                }
            }
        }
    }

    let steps_json: Vec<Value> = steps
        .into_iter()
        .map(|s| {
            json!({
                "path": s.path,
                "old": s.old.map(|(m, o)| json!({"mode": m, "oid": o})),
                "new": s.new.map(|(m, o)| json!({"mode": m, "oid": o})),
                "current": s.current,
                "action": s.action,
                "data_b64": s.data_b64,
                "executable": s.executable,
                "carried": s.carried,
                "disposed": s.disposed,
            })
        })
        .collect();
    let refusals_json: Vec<Value> = refusals.into_iter().map(|(p, r)| json!([p, r])).collect();
    Ok(json!({
        "steps": steps_json,
        "refusals": refusals_json,
        "hashed": hashed,
    }))
}

pub fn cl_revalidate_rust(
    top: &str,
    branch_ref: &str,
    head: &str,
    steps: &[Value],
    observed: &Map<String, Value>,
    roots: &[String],
    untracked: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let step_paths: Vec<&str> = steps
        .iter()
        .filter_map(|s| s.get("path").and_then(Value::as_str))
        .collect();

    // Run every independent read-only validation query in parallel while
    // holding IndexLock, then evaluate failures in strict canonical priority.
    let (branch_res, rev_res, busy_res, unmerged_res, listed_res, preimage_res, untracked_res) =
        std::thread::scope(|scope| {
            let h_branch = scope.spawn(|| {
                cl_git(
                    top_p,
                    &["symbolic-ref", "-q", "HEAD"],
                    env,
                    &[],
                    None,
                    false,
                )
            });
            let h_rev = scope.spawn(|| cl_rev(top_p, branch_ref, env));
            let h_busy = scope.spawn(|| cl_operations_in_progress(top_p, env));
            let h_unmerged =
                scope.spawn(|| cl_git(top_p, &["ls-files", "-u", "-z"], env, &[], None, true));
            let h_listed = (!step_paths.is_empty()).then(|| {
                let step_paths = &step_paths;
                scope.spawn(move || {
                    let mut args = vec!["ls-files", "-s", "-v", "-z", "--"];
                    args.extend(step_paths.iter().copied());
                    cl_git(top_p, &args, env, &[], None, true)
                })
            });
            let h_preimage = scope.spawn(|| -> ProjectResult<bool> {
                let mut checks: Vec<(&str, &str, Option<&Value>)> =
                    Vec::with_capacity(steps.len() + observed.len());
                for step in steps {
                    checks.push((
                        step.get("path").and_then(Value::as_str).unwrap_or(""),
                        step.get("current_kind")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        step.get("current_fingerprint"),
                    ));
                }
                for (path, obs) in observed {
                    checks.push((
                        path.as_str(),
                        obs.get("kind").and_then(Value::as_str).unwrap_or(""),
                        obs.get("fingerprint"),
                    ));
                }
                if checks.len() <= 1 {
                    for (path, expected_kind, expected_fp) in checks {
                        let now = cl_read_current(top, path, false)?;
                        if now.get("kind").and_then(Value::as_str) != Some(expected_kind)
                            || now.get("fingerprint") != expected_fp
                        {
                            return Ok(false);
                        }
                    }
                    return Ok(true);
                }
                let workers = std::thread::available_parallelism()
                    .map(usize::from)
                    .unwrap_or(1)
                    .min(checks.len());
                let chunk_size = checks.len().div_ceil(workers);
                let results: Vec<ProjectResult<bool>> = std::thread::scope(|inner| {
                    let handles: Vec<_> = checks
                        .chunks(chunk_size)
                        .map(|chunk| {
                            inner.spawn(move || -> ProjectResult<bool> {
                                for &(path, expected_kind, expected_fp) in chunk {
                                    let now = cl_read_current(top, path, false)?;
                                    if now.get("kind").and_then(Value::as_str)
                                        != Some(expected_kind)
                                        || now.get("fingerprint") != expected_fp
                                    {
                                        return Ok(false);
                                    }
                                }
                                Ok(true)
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|h| {
                            h.join().unwrap_or_else(|_| {
                                Err(landing_err("preimage check worker panicked"))
                            })
                        })
                        .collect()
                });
                for res in results {
                    if !res? {
                        return Ok(false);
                    }
                }
                Ok(true)
            });
            let h_untracked =
                (!roots.is_empty()).then(|| scope.spawn(|| cl_untracked_rust(top_p, roots, env)));

            let branch_res = h_branch
                .join()
                .unwrap_or_else(|_| Err(landing_err("symbolic-ref worker panicked")));
            let rev_res = h_rev
                .join()
                .unwrap_or_else(|_| Err(landing_err("rev-parse worker panicked")));
            let busy_res = h_busy
                .join()
                .unwrap_or_else(|_| Err(landing_err("operations-in-progress worker panicked")));
            let unmerged_res = h_unmerged
                .join()
                .unwrap_or_else(|_| Err(landing_err("ls-files -u worker panicked")));
            let listed_res = h_listed.map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(landing_err("ls-files -s worker panicked")))
            });
            let preimage_res = h_preimage
                .join()
                .unwrap_or_else(|_| Err(landing_err("preimage check worker panicked")));
            let untracked_res = h_untracked.map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err(landing_err("untracked check worker panicked")))
            });
            (
                branch_res,
                rev_res,
                busy_res,
                unmerged_res,
                listed_res,
                preimage_res,
                untracked_res,
            )
        });

    let current_branch = branch_res?.stdout_str();
    if current_branch.trim() != branch_ref {
        return Ok(refused_json(
            "the checkout switched branches during landing",
            Vec::new(),
            "",
        ));
    }
    if rev_res? != head {
        return Ok(replan_json());
    }
    let busy = busy_res?;
    if !busy.is_empty() {
        return Ok(refused_json(
            &format!("an operation is in progress ({})", busy.join(", ")),
            Vec::new(),
            "Rerun after it finishes.",
        ));
    }
    let unmerged = unmerged_res?.stdout_str();
    if !unmerged.is_empty() {
        return Ok(refused_json(
            "the checkout has unresolved merge conflicts",
            Vec::new(),
            "",
        ));
    }
    if let Some(listed_out) = listed_res {
        let listed = listed_out?.stdout_str();
        let staged = cl_check_staged(&listed, steps);
        if !staged.is_empty() {
            return Ok(refused_json(
                "the checkout has staged changes on paths this landing changes",
                staged,
                "Rerun after that change is committed or unstaged by its owner.",
            ));
        }
    }
    if !preimage_res? {
        return Ok(replan_json());
    }
    if let Some(now_untracked_res) = untracked_res {
        let now_untracked = now_untracked_res?;
        let mut expected_untracked: Vec<String> = untracked.to_vec();
        expected_untracked.sort();
        expected_untracked.dedup();
        if now_untracked != expected_untracked {
            return Ok(replan_json());
        }
    }
    Ok(json!({ "status": "ok" }))
}

struct PreparedLandingIndex(PathBuf);

impl Drop for PreparedLandingIndex {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn prepare_landing_index(
    index: &Path,
    top: &str,
    index_steps: &[Value],
    oid_length: usize,
    pid: u32,
    env: &HashMap<String, String>,
) -> ProjectResult<PreparedLandingIndex> {
    let parent = index
        .parent()
        .ok_or_else(|| landing_err("index path has no parent directory"))?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let prepared_path = parent.join(format!("index.git-land-{pid}-{seq}"));
    let mut file =
        fs::File::open(index).map_err(|e| landing_err(format!("open index failed: {e}")))?;
    let mut target = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&prepared_path)
        .map_err(|e| landing_err(format!("create private index failed: {e}")))?;
    let prepared = PreparedLandingIndex(prepared_path);
    std::io::copy(&mut file, &mut target)
        .map_err(|e| landing_err(format!("copy index failed: {e}")))?;
    let permissions = file
        .metadata()
        .map_err(|e| landing_err(e.to_string()))?
        .permissions();
    target
        .set_permissions(permissions)
        .map_err(|e| landing_err(e.to_string()))?;
    drop(target);
    let records = cl_index_records(index_steps, oid_length);
    let prep_s = prepared.0.to_string_lossy().into_owned();
    cl_git(
        Path::new(top),
        &["update-index", "-z", "--index-info"],
        env,
        &[("GIT_INDEX_FILE", prep_s.as_str())],
        Some(records.as_bytes()),
        true,
    )?;
    Ok(prepared)
}

// ═════════════════════════════════════════════════════════════════════════════
// 4. Branch Landing pure-Rust Git Engine (`w14e_bl_*`)
// ═════════════════════════════════════════════════════════════════════════════

/// Coalesced single-wave preflight + validation for publication paths that do
/// not need a worktree-directory lookup (avoiding scanning hundreds of linked
/// worktrees and collapsing two sequential git waves into one parallel wave).
pub(super) fn bl_land_now_preflight_and_validate_rust(
    top: &str,
    branch: &str,
    expected_target: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let (branch_res, source_ref_res, source_rev_res, busy_res, fm_res) =
        std::thread::scope(|scope| {
            let h_branch = scope.spawn(|| {
                cl_git(
                    top_p,
                    &["symbolic-ref", "-q", "HEAD"],
                    env,
                    &[],
                    None,
                    false,
                )
            });
            let h_source_ref = scope.spawn(|| {
                cl_git(
                    top_p,
                    &["rev-parse", "--symbolic-full-name", branch],
                    env,
                    &[],
                    None,
                    false,
                )
            });
            let h_source_rev = scope.spawn(|| cl_rev(top_p, branch, env));
            let h_busy = scope.spawn(|| cl_operations_in_progress(top_p, env));
            let h_fm = scope.spawn(|| {
                cl_git(
                    top_p,
                    &["config", "--bool", "core.fileMode"],
                    env,
                    &[],
                    None,
                    false,
                )
            });
            (
                h_branch
                    .join()
                    .unwrap_or_else(|_| Err(landing_err("symbolic-ref worker panicked"))),
                h_source_ref
                    .join()
                    .unwrap_or_else(|_| Err(landing_err("rev-parse worker panicked"))),
                h_source_rev
                    .join()
                    .unwrap_or_else(|_| Err(landing_err("rev-parse commit worker panicked"))),
                h_busy
                    .join()
                    .unwrap_or_else(|_| Err(landing_err("operations-in-progress worker panicked"))),
                h_fm.join()
                    .unwrap_or_else(|_| Err(landing_err("core.fileMode worker panicked"))),
            )
        });
    let branch_ref = branch_res?.stdout_str().trim().to_owned();
    if !branch_ref.starts_with("refs/heads/") {
        return Ok(refused_json(
            &format!("{top} has no checked-out branch to land on"),
            Vec::new(),
            "",
        ));
    }
    if let Some(expected) = expected_target {
        if expected != branch_ref {
            return Err(landing_err("the integration checkout changed branches"));
        }
    }
    let source_ref = source_ref_res?.stdout_str().trim().to_owned();
    let is_branch = source_ref.starts_with("refs/heads/");
    let label = if let Some(stripped) = source_ref.strip_prefix("refs/heads/") {
        stripped.to_owned()
    } else {
        truncate_chars(branch, 12).to_owned()
    };
    let source = source_rev_res?;
    if source.is_empty() {
        return Ok(refused_json(
            &format!("'{branch}' does not name a commit"),
            Vec::new(),
            "",
        ));
    }
    if source_ref == branch_ref {
        return Ok(refused_json(
            &format!("{branch} is the branch checked out in {top}"),
            Vec::new(),
            "",
        ));
    }
    let busy = busy_res?;
    if !busy.is_empty() {
        return Ok(refused_json(
            &format!("{top} has an operation in progress ({})", busy.join(", ")),
            Vec::new(),
            "Rerun after it finishes.",
        ));
    }
    let fm = fm_res?.stdout_str();
    let file_mode = fm.trim() != "false";
    Ok(json!({
        "status": "ok",
        "branch_ref": branch_ref,
        "target": branch_ref.strip_prefix("refs/heads/").unwrap_or(&branch_ref),
        "source_ref": source_ref,
        "is_branch": is_branch,
        "label": label,
        "source": source,
        "file_mode": file_mode,
    }))
}

pub fn bl_loop_head_state_rust(
    top: &str,
    branch_ref: &str,
    source: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let head = cl_rev(top_p, branch_ref, env)?;
    let (ancestor_res, inputs_res, head_tree_res) = std::thread::scope(|scope| {
        let h_anc = scope.spawn(|| bl_is_ancestor(top_p, source, &head, env));
        let h_inputs = scope.spawn(|| {
            cl_git(
                top_p,
                &[
                    "for-each-ref",
                    "--format=%(objectname)",
                    "refs/tofu/inputs/",
                ],
                env,
                &[],
                None,
                true,
            )
        });
        let head_tree_spec = format!("{head}^{{tree}}");
        let h_tree = scope
            .spawn(move || cl_git(top_p, &["rev-parse", &head_tree_spec], env, &[], None, true));
        (
            h_anc
                .join()
                .unwrap_or_else(|_| Err(landing_err("merge-base worker panicked"))),
            h_inputs
                .join()
                .unwrap_or_else(|_| Err(landing_err("for-each-ref worker panicked"))),
            h_tree
                .join()
                .unwrap_or_else(|_| Err(landing_err("rev-parse tree worker panicked"))),
        )
    });
    let already_merged = ancestor_res?;
    if already_merged {
        return Ok(json!({
            "status": "already-merged",
            "head": head,
        }));
    }
    // Check task-input snapshots in the same round-trip!
    let inputs_out = inputs_res?.stdout_str();
    let inputs: HashSet<&str> = inputs_out.split_whitespace().collect();
    if !inputs.is_empty() {
        let range = format!("{branch_ref}..{source}");
        let rev_out = cl_git(top_p, &["rev-list", &range], env, &[], None, true)?.stdout_str();
        let mut snapshots: Vec<&str> = rev_out
            .split_whitespace()
            .filter(|oid| inputs.contains(oid))
            .collect();
        snapshots.sort_unstable();
        snapshots.dedup();
        if !snapshots.is_empty() {
            let mut paths = Vec::new();
            for snap in &snapshots {
                let dt = cl_git(
                    top_p,
                    &[
                        "diff-tree",
                        "--root",
                        "--no-commit-id",
                        "--name-only",
                        "-r",
                        "-z",
                        snap,
                    ],
                    env,
                    &[],
                    None,
                    true,
                )?
                .stdout_str();
                for p in dt.split('\0').filter(|s| !s.is_empty()) {
                    paths.push(format!("{snap}: {p}"));
                }
            }
            let branch = branch_ref.strip_prefix("refs/heads/").unwrap_or(branch_ref);
            return Ok(refused_json(
                &format!(
                    "the landing range contains a task-input snapshot commit: {}",
                    snapshots.join(", ")
                ),
                paths,
                &format!(
                    "Create a fresh worktree from the shared checkout {top} at its current branch \
                     {branch} ({branch_ref}), then cherry-pick only your own commits onto a new \
                     branch and land that branch. Do not start from the task workspace's HEAD."
                ),
            ));
        }
    }
    let head_tree = head_tree_res?.stdout_str().trim().to_owned();
    Ok(json!({
        "status": "ok",
        "head": head,
        "head_tree": head_tree,
    }))
}

pub fn bl_fast_forward_check_rust(
    top: &str,
    head: &str,
    source: &str,
    head_ref: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    if !bl_is_ancestor(top_p, head, source, env)? {
        return Ok(json!({ "status": "not_ff" }));
    }
    let tree = cl_git(
        top_p,
        &["rev-parse", &format!("{source}^{{tree}}")],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned();
    if !head_ref.is_empty() {
        if let Some(replayed) = git_lanes_engine::lanes_replayed_tree(top, head_ref, &tree, env) {
            if replayed != head && git_lanes_engine::lanes_is_checkpoint_commit(top, source, env)? {
                let s12 = truncate_chars(source, 12);
                let r12 = truncate_chars(&replayed, 12);
                return Ok(refused_json(
                    "the lane submission reproduces an earlier state of the shared branch",
                    Vec::new(),
                    &format!(
                        "{s12} has the tree of {r12}; publishing it would \
                         revert the commits after that state. Commit the intended revert \
                         explicitly on the branch, then rerun."
                    ),
                ));
            }
        }
    }
    Ok(json!({ "status": "ff", "tree": tree }))
}

pub fn bl_merge_tree_in_memory_rust(
    top: &str,
    head: &str,
    source: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top_p = Path::new(top);
    let merged = cl_git(
        top_p,
        &[
            "merge-tree",
            "--write-tree",
            "--no-messages",
            "-z",
            head,
            source,
        ],
        env,
        &[],
        None,
        false,
    )?;
    let cls = bl_classify_merge_tree(
        i64::from(merged.code),
        &merged.stdout_str(),
        &merged.stderr_str(),
    );
    let st = cls.get("status").and_then(Value::as_str).unwrap_or("");
    if st == "ok" {
        return Ok(json!({
            "status": "ok",
            "tree": cls["tree"],
        }));
    }
    if st == "unrelated" {
        return Ok(refused_json(
            "the branch shares no history with the current branch",
            Vec::new(),
            "",
        ));
    }
    if st == "unsupported" {
        return Ok(json!({ "status": "unsupported" }));
    }
    if st != "conflict" {
        let detail = cls
            .get("detail")
            .and_then(Value::as_str)
            .unwrap_or("merge-tree failed");
        return Err(landing_err(detail));
    }
    let partial_tree = cls
        .get("partial_tree")
        .and_then(Value::as_str)
        .unwrap_or("");
    let stage_records: Vec<String> = cls
        .get("stage_records")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let cplan = bl_conflict_plan(partial_tree, &stage_records);
    let initial_paths: Vec<String> = cplan
        .get("paths")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let removals = cplan.get("removals").and_then(Value::as_str).unwrap_or("");
    let stage_stdin = cplan
        .get("stage_stdin")
        .and_then(Value::as_str)
        .unwrap_or("");
    let tmp = TempDirGuard::new("git-land-merge-idx-")?;
    let idx = tmp.path().join("index");
    let idx_s = idx.to_string_lossy().into_owned();
    let extra = [("GIT_INDEX_FILE", idx_s.as_str())];
    cl_git(top_p, &["read-tree", partial_tree], env, &extra, None, true)?;
    if !removals.is_empty() {
        cl_git(
            top_p,
            &["update-index", "-z", "--index-info"],
            env,
            &extra,
            Some(removals.as_bytes()),
            true,
        )?;
    }
    if !stage_stdin.is_empty() {
        cl_git(
            top_p,
            &["update-index", "-z", "--index-info"],
            env,
            &extra,
            Some(stage_stdin.as_bytes()),
            true,
        )?;
    }
    let remaining = if !initial_paths.is_empty() {
        resolve_insertion_conflicts_rust(top_p, &initial_paths, &idx_s, env)?
    } else {
        Vec::new()
    };
    if remaining.is_empty() {
        let tree = cl_git(top_p, &["write-tree"], env, &extra, None, true)?
            .stdout_str()
            .trim()
            .to_owned();
        return Ok(json!({ "status": "ok", "tree": tree }));
    }
    let unmerged = cl_git(top_p, &["ls-files", "-u", "-z"], env, &extra, None, true)?;
    let conflict_stages =
        crate::radar_queue_core::mq_fingerprint("", &encode_b64(&unmerged.stdout), "");
    let all_gen = bl_all_generated(top_p, &remaining, env)?;
    let advice = bl_conflict_advice(all_gen);
    let mut refusal = refused_json(
        "the branch conflicts with the current branch",
        remaining,
        &advice,
    );
    refusal["conflict_stages"] = json!(conflict_stages);
    Ok(refusal)
}

pub fn bl_commit_tree_rust(
    top: &str,
    tree: &str,
    head: &str,
    source: &str,
    message: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    Ok(cl_git(
        Path::new(top),
        &["commit-tree", tree, "-p", head, "-p", source, "-m", message],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str()
    .trim()
    .to_owned())
}

// ═════════════════════════════════════════════════════════════════════════════
// 3. Two-Tier Integration-Branch Auto-Landing & Multi-Prereq Merge Synthesis
// ═════════════════════════════════════════════════════════════════════════════

/// Canonical ref prefix for Layer 1 integration branches (`refs/heads/tofu/integration/<slug>`).
pub const INTEGRATION_REF_PREFIX: &str = "refs/heads/tofu/integration/";

/// Compute the Git zero object ID matching the repository's hash length
/// (40 zeros for SHA-1, 64 zeros for SHA-256).
pub(crate) fn zero_oid_for(oid: &str) -> String {
    let len = if matches!(oid.len(), 40 | 64) {
        oid.len()
    } else {
        40
    };
    "0".repeat(len)
}

/// Structured conflict returned when syncing an integration ref into a dirty
/// canonical checkout whose uncommitted files overlap the integration delta.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutConflict {
    pub overlapping_paths: Vec<String>,
    pub integration_ref: String,
    pub ahead_count: usize,
}

fn sanitize_ref_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches(|c| c == '-' || c == '.');
    if trimmed.is_empty() {
        "head".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn resolve_repo_top(repo_root: &Path, env: &HashMap<String, String>) -> ProjectResult<PathBuf> {
    let out = cl_git(
        repo_root,
        &["rev-parse", "--show-toplevel"],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    let trimmed = out.trim();
    if trimmed.is_empty() {
        return Err(landing_err(format!(
            "{} is not a Git repository",
            repo_root.display()
        )));
    }
    Ok(PathBuf::from(trimmed))
}

/// Derive the default Layer 1 integration ref name for `repo_root`
/// (`refs/heads/tofu/integration/<current-branch-slug>`).
pub fn default_integration_ref_name(repo_root: &Path) -> ProjectResult<String> {
    let env: HashMap<String, String> = std::env::vars().collect();
    default_integration_ref_name_with_env(repo_root, &env)
}

pub fn default_integration_ref_name_with_env(
    repo_root: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let top = resolve_repo_top(repo_root, env)?;
    let sym = cl_git(
        &top,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
        env,
        &[],
        None,
        false,
    )?;
    let slug = if sym.code == 0 {
        let name = sym.stdout_str();
        let stripped = name
            .trim()
            .strip_prefix("tofu/integration/")
            .unwrap_or(name.trim());
        sanitize_ref_slug(stripped)
    } else {
        "head".to_owned()
    };
    Ok(format!("{INTEGRATION_REF_PREFIX}{slug}"))
}

/// Normalize a user-supplied integration ref name or slug into a validated full
/// `refs/heads/...` reference.
pub fn normalize_integration_ref_name(
    repo_root: &Path,
    integration_ref_name: &str,
) -> ProjectResult<String> {
    let env: HashMap<String, String> = std::env::vars().collect();
    normalize_integration_ref_name_with_env(repo_root, integration_ref_name, &env)
}

pub fn normalize_integration_ref_name_with_env(
    repo_root: &Path,
    integration_ref_name: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let top = resolve_repo_top(repo_root, env)?;
    let trimmed = integration_ref_name.trim();
    let full = if trimmed.is_empty() {
        default_integration_ref_name_with_env(&top, env)?
    } else if trimmed.starts_with("refs/heads/") {
        trimmed.to_owned()
    } else if trimmed.starts_with("tofu/integration/") {
        format!("refs/heads/{trimmed}")
    } else {
        format!("{INTEGRATION_REF_PREFIX}{}", sanitize_ref_slug(trimmed))
    };
    let check = cl_git(&top, &["check-ref-format", &full], env, &[], None, false)?;
    if check.code != 0 {
        return Err(ProjectError::value(format!(
            "invalid integration ref name: {full:?}"
        )));
    }
    Ok(full)
}

fn canonical_dirty_paths(
    top: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<BTreeSet<String>> {
    let out = cl_git(
        top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
        env,
        &[],
        None,
        true,
    )?;
    let mut dirty = BTreeSet::new();
    let mut entries = out.stdout.split(|&b| b == 0).peekable();
    while let Some(raw) = entries.next() {
        if raw.len() < 4 {
            continue;
        }
        let status_x = raw[0];
        let status_y = raw[1];
        if let Ok(path) = std::str::from_utf8(&raw[3..]) {
            if !path.is_empty() {
                dirty.insert(path.to_owned());
            }
        }
        if matches!(status_x, b'R' | b'C') || matches!(status_y, b'R' | b'C') {
            if let Some(orig) = entries.next() {
                if let Ok(orig_path) = std::str::from_utf8(orig) {
                    if !orig_path.is_empty() {
                        dirty.insert(orig_path.to_owned());
                    }
                }
            }
        }
    }
    Ok(dirty)
}

fn diff_changed_paths(
    top: &Path,
    base: &str,
    tip: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<String>> {
    let out = cl_git(
        top,
        &["diff", "--name-only", "--no-renames", "-z", base, tip],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    let mut paths: Vec<String> = out
        .split('\0')
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn commit_tree_with_parents(
    top: &Path,
    tree: &str,
    parents: &[&str],
    message: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<String> {
    let mut args: Vec<&str> = Vec::with_capacity(3 + parents.len() * 2);
    args.push("commit-tree");
    args.push(tree);
    for p in parents {
        args.push("-p");
        args.push(p);
    }
    args.push("-m");
    args.push(message);

    // Ensure commit-tree never fails in repos lacking local git user.name/email.
    let mut fallback_env: Vec<(&str, &str)> = Vec::new();
    let has_author_name = env
        .get("GIT_AUTHOR_NAME")
        .is_some_and(|v| !v.trim().is_empty())
        || cl_git(
            top,
            &["config", "--get", "user.name"],
            env,
            &[],
            None,
            false,
        )
        .ok()
        .is_some_and(|o| o.code == 0 && !o.stdout_str().trim().is_empty());
    let has_author_email = env
        .get("GIT_AUTHOR_EMAIL")
        .is_some_and(|v| !v.trim().is_empty())
        || cl_git(
            top,
            &["config", "--get", "user.email"],
            env,
            &[],
            None,
            false,
        )
        .ok()
        .is_some_and(|o| o.code == 0 && !o.stdout_str().trim().is_empty());
    if !has_author_name {
        fallback_env.push(("GIT_AUTHOR_NAME", "ToFu Integration"));
        fallback_env.push(("GIT_COMMITTER_NAME", "ToFu Integration"));
    }
    if !has_author_email {
        fallback_env.push(("GIT_AUTHOR_EMAIL", "integration@tofu.local"));
        fallback_env.push(("GIT_COMMITTER_EMAIL", "integration@tofu.local"));
    }

    Ok(cl_git(top, &args, env, &fallback_env, None, true)?
        .stdout_str()
        .trim()
        .to_owned())
}

fn rev_list_ahead_count(
    top: &Path,
    base: &str,
    tip: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<usize> {
    let range = format!("{base}..{tip}");
    let out = cl_git(top, &["rev-list", "--count", &range], env, &[], None, true)?.stdout_str();
    Ok(out.trim().parse::<usize>().unwrap_or(0))
}

/// Layer 1 zero-working-tree-mutation landing: merges `branch_ref` cleanly into
/// `refs/heads/tofu/integration/<slug>` using `git merge-tree --write-tree` and
/// updates the ref atomically via `git update-ref` CAS, even when the canonical
/// checkout has overlapping uncommitted edits.
/// Verify and pin a local worktree branch checkpoint without touching
/// `tofu-merge-queue.json`.
///
/// When `explicit_branch` is `None`, requires a clean worktree with committed
/// changes; if `HEAD` is detached, pins a local `checkpoint/<owner>` branch at
/// `HEAD` so the Coordinator's `review_project_work(action="accept", land=true)`
/// can land it directly via `publication::land`.
pub fn verify_worktree_checkpoint(
    workspace: &Path,
    owner: &str,
    explicit_branch: Option<&str>,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top = resolve_repo_top(workspace, env)?;
    let top_display = top.display().to_string();
    if let Some(raw_branch) = explicit_branch.map(str::trim).filter(|s| !s.is_empty()) {
        if raw_branch.starts_with('-') {
            return Err(ProjectError::value("expected a branch name or commit"));
        }
        let tip = cl_rev(&top, &format!("{raw_branch}^{{commit}}"), env)?;
        if tip.is_empty() {
            return Err(landing_err(format!(
                "'{raw_branch}' does not name a commit in {top_display}"
            )));
        }
        return Ok(json!({
            "status": "submitted",
            "state": "ready",
            "branch": raw_branch,
            "sourceTip": tip,
            "commit": tip,
            "workspace": top_display,
            "owner": owner,
        }));
    }

    let status = cl_git(
        &top,
        &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        env,
        &[],
        None,
        true,
    )?;
    if !status.stdout.is_empty() {
        let mut dirty_entries = Vec::new();
        let mut iter = status.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
        while let Some(entry) = iter.next() {
            let text = String::from_utf8_lossy(entry);
            if text.starts_with('R') || text.starts_with('C') {
                let _ = iter.next();
            }
            dirty_entries.push(text.trim().to_owned());
        }
        let shown: Vec<&str> = dirty_entries.iter().take(12).map(String::as_str).collect();
        let suffix = if dirty_entries.len() > shown.len() {
            format!(", ... (+{} more)", dirty_entries.len() - shown.len())
        } else {
            String::new()
        };
        return Err(landing_err(format!(
            "commit the verified writer changes before submitting the checkpoint (dirty worktree entries ({}): {}{suffix})",
            dirty_entries.len(),
            shown.join(", ")
        )));
    }

    let tip = cl_rev(&top, "HEAD^{commit}", env)?;
    if tip.is_empty() {
        return Err(landing_err(format!(
            "cannot checkpoint an unborn branch without commits in {top_display}"
        )));
    }
    let sym = cl_git(
        &top,
        &["symbolic-ref", "-q", "--short", "HEAD"],
        env,
        &[],
        None,
        false,
    )?;
    let branch = if sym.code == 0 && !sym.stdout_str().trim().is_empty() {
        sym.stdout_str().trim().to_owned()
    } else {
        let sanitized: String = owner
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let slug = sanitized.trim_matches(['-', '.']);
        let name = format!(
            "checkpoint/{}",
            if slug.is_empty() { "worktree" } else { slug }
        );
        cl_git(
            &top,
            &["update-ref", &format!("refs/heads/{name}"), &tip],
            env,
            &[],
            None,
            true,
        )?;
        name
    };
    Ok(json!({
        "status": "checkpointed",
        "state": "ready",
        "branch": branch,
        "sourceTip": tip,
        "commit": tip,
        "workspace": top_display,
        "owner": owner,
    }))
}

pub fn land_to_integration_ref(
    repo_root: &Path,
    branch_ref: &str,
    integration_ref_name: &str,
) -> ProjectResult<Value> {
    let env: HashMap<String, String> = std::env::vars().collect();
    land_to_integration_ref_with_env(repo_root, branch_ref, integration_ref_name, &env)
}

pub fn land_to_integration_ref_with_env(
    repo_root: &Path,
    branch_ref: &str,
    integration_ref_name: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let trimmed_branch = branch_ref.trim();
    if trimmed_branch.is_empty() || trimmed_branch.starts_with('-') {
        return Err(ProjectError::value("expected a branch name or commit"));
    }
    let top = resolve_repo_top(repo_root, env)?;
    let top_str = top.to_string_lossy().into_owned();
    let head_oid = cl_rev(&top, "HEAD", env)?;
    if head_oid.is_empty() {
        return Err(landing_err(format!(
            "cannot resolve HEAD in {}",
            top.display()
        )));
    }
    let source_oid = cl_rev(&top, trimmed_branch, env)?;
    if source_oid.is_empty() {
        return Ok(json!({
            "status": "branch_tip_unavailable",
            "reason": format!("cannot resolve branch tip {trimmed_branch:?} in {}", top.display()),
            "base": head_oid,
        }));
    }
    let integration_ref = normalize_integration_ref_name_with_env(&top, integration_ref_name, env)?;

    let zero_oid = zero_oid_for(&head_oid);
    let (merge_commit, base_oid) = loop {
        let current_int_oid = cl_rev(&top, &integration_ref, env)?;
        let expected_old = if current_int_oid.is_empty() {
            zero_oid.as_str()
        } else {
            current_int_oid.as_str()
        };

        // Seed from HEAD if absent or behind HEAD; if diverged from HEAD, try
        // pulling HEAD forward into the integration lineage in memory first.
        let base_oid = if current_int_oid.is_empty()
            || bl_is_ancestor(&top, &current_int_oid, &head_oid, env)?
        {
            head_oid.clone()
        } else if bl_is_ancestor(&top, &head_oid, &current_int_oid, env)? {
            current_int_oid.clone()
        } else {
            let sync_head =
                bl_merge_tree_in_memory_rust(&top_str, &current_int_oid, &head_oid, env)?;
            if sync_head.get("status").and_then(Value::as_str) == Some("ok") {
                if let Some(tree) = sync_head.get("tree").and_then(Value::as_str) {
                    commit_tree_with_parents(
                        &top,
                        tree,
                        &[&current_int_oid, &head_oid],
                        &format!("Sync HEAD into '{integration_ref}'"),
                        env,
                    )?
                } else {
                    return Err(landing_err(
                        "merge-tree returned ok without a tree OID when syncing HEAD",
                    ));
                }
            } else {
                let mut refusal = sync_head;
                if let Some(obj) = refusal.as_object_mut() {
                    obj.insert("integrationRef".to_owned(), json!(integration_ref));
                    obj.insert("base".to_owned(), json!(current_int_oid));
                    obj.insert("canonicalHead".to_owned(), json!(head_oid));
                }
                return Ok(refusal);
            }
        };

        if source_oid == base_oid || bl_is_ancestor(&top, &source_oid, &base_oid, env)? {
            let in_head =
                source_oid == head_oid || bl_is_ancestor(&top, &source_oid, &head_oid, env)?;
            let effective_tip = if current_int_oid.is_empty() {
                head_oid.clone()
            } else {
                current_int_oid.clone()
            };
            let overlap = if in_head {
                Vec::new()
            } else {
                let changed = diff_changed_paths(&top, &head_oid, &effective_tip, env)?;
                let dirty = canonical_dirty_paths(&top, env)?;
                changed
                    .into_iter()
                    .filter(|p| dirty.contains(p))
                    .collect::<Vec<_>>()
            };
            return Ok(json!({
                "status": "already-merged",
                "integrationRef": integration_ref,
                "mergeCommit": effective_tip,
                "commit": effective_tip,
                "base": base_oid,
                "canonicalHead": head_oid,
                "branchTip": source_oid,
                "canonicalSynced": in_head,
                "canonicalOverlapPaths": overlap,
                "reason": format!("branch {trimmed_branch} has no commits beyond base; nothing to land"),
            }));
        }

        let merged = bl_merge_tree_in_memory_rust(&top_str, &base_oid, &source_oid, env)?;
        if merged.get("status").and_then(Value::as_str) != Some("ok") {
            let mut refusal = merged;
            if let Some(obj) = refusal.as_object_mut() {
                obj.insert("integrationRef".to_owned(), json!(integration_ref));
                obj.insert("base".to_owned(), json!(base_oid));
                obj.insert("branchTip".to_owned(), json!(source_oid));
            }
            return Ok(refusal);
        }
        let tree = merged
            .get("tree")
            .and_then(Value::as_str)
            .ok_or_else(|| landing_err("merge-tree returned ok without a tree OID"))?;
        let commit = commit_tree_with_parents(
            &top,
            tree,
            &[&base_oid, &source_oid],
            &format!("Merge '{trimmed_branch}' into '{integration_ref}'"),
            env,
        )?;

        let updated = cl_git(
            &top,
            &["update-ref", &integration_ref, &commit, expected_old],
            env,
            &[],
            None,
            false,
        )?;
        if updated.code == 0 {
            break (commit, base_oid);
        }
        let observed = cl_rev(&top, &integration_ref, env)?;
        if observed != current_int_oid {
            // Concurrent CAS update advanced the integration ref; retry against
            // the new tip.
            continue;
        }
        return Err(landing_err(format!(
            "git update-ref {integration_ref} failed: {}",
            truncate_chars(updated.stderr_str().trim(), 800)
        )));
    };

    let changed_paths = diff_changed_paths(&top, &head_oid, &merge_commit, env)?;
    let dirty_paths = canonical_dirty_paths(&top, env)?;
    let canonical_overlap_paths: Vec<String> = changed_paths
        .iter()
        .filter(|p| dirty_paths.contains(*p))
        .cloned()
        .collect();

    Ok(json!({
        "status": "landed_integration",
        "integrationRef": integration_ref,
        "mergeCommit": merge_commit,
        "commit": merge_commit,
        "base": base_oid,
        "canonicalHead": head_oid,
        "branchTip": source_oid,
        "canonicalSynced": false,
        "canonicalOverlapPaths": canonical_overlap_paths,
        "changedPaths": changed_paths,
    }))
}

/// Layer 2 sync: advances the canonical checkout cleanly to match
/// `integration_ref_name` when no overlapping dirty edits exist, or returns a
/// structured `CheckoutConflict { overlappingPaths, integrationRef, aheadCount }`
/// without touching any working file.
pub fn sync_integration_ref_to_checkout(
    repo_root: &Path,
    integration_ref_name: &str,
) -> ProjectResult<Value> {
    let env: HashMap<String, String> = std::env::vars().collect();
    sync_integration_ref_to_checkout_with_env(repo_root, integration_ref_name, &env)
}

pub fn sync_integration_ref_to_checkout_with_env(
    repo_root: &Path,
    integration_ref_name: &str,
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top = resolve_repo_top(repo_root, env)?;
    let head_oid = cl_rev(&top, "HEAD", env)?;
    if head_oid.is_empty() {
        return Err(landing_err(format!(
            "cannot resolve HEAD in {}",
            top.display()
        )));
    }
    let integration_ref = normalize_integration_ref_name_with_env(&top, integration_ref_name, env)?;
    let int_oid = cl_rev(&top, &integration_ref, env)?;
    if int_oid.is_empty() {
        return Ok(json!({
            "status": "missing",
            "integrationRef": integration_ref,
            "canonicalHead": head_oid,
            "aheadCount": 0,
            "canonicalSynced": true,
        }));
    }
    let ahead_count = rev_list_ahead_count(&top, &head_oid, &int_oid, env)?;
    if ahead_count == 0 || bl_is_ancestor(&top, &int_oid, &head_oid, env)? {
        return Ok(json!({
            "status": "already_synced",
            "integrationRef": integration_ref,
            "canonicalHead": head_oid,
            "integrationCommit": int_oid,
            "aheadCount": 0,
            "canonicalSynced": true,
        }));
    }

    let short_branch = integration_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(&integration_ref);
    match publication::land(&top, short_branch, env) {
        Ok(receipt) => match receipt.get("status").and_then(Value::as_str) {
            Some("landed" | "already-merged") => {
                // Clean up the synced integration ref via CAS so it never
                // lingers or causes future divergence.
                let _ = cl_git(
                    &top,
                    &["update-ref", "-d", &integration_ref, &int_oid],
                    env,
                    &[],
                    None,
                    false,
                );
                Ok(json!({
                    "status": "synced",
                    "integrationRef": integration_ref,
                    "commit": receipt.get("commit").cloned().unwrap_or_else(|| json!(int_oid)),
                    "aheadCount": 0,
                    "canonicalSynced": true,
                    "receipt": receipt,
                }))
            }
            Some("refused") => {
                let reason = receipt
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("landing_refused");
                let paths: Vec<String> = receipt
                    .get("paths")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|entry| {
                                entry.split_once(": ").map_or(entry, |(p, _)| p).to_owned()
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let is_checkout_conflict = reason.contains("local edits overlap")
                    || reason.contains("staged changes")
                    || reason.contains("changes a file into a directory");
                if is_checkout_conflict {
                    let conflict = CheckoutConflict {
                        overlapping_paths: paths,
                        integration_ref,
                        ahead_count,
                    };
                    Ok(json!({
                        "status": "checkout_conflict",
                        "kind": "CheckoutConflict",
                        "integrationRef": conflict.integration_ref,
                        "integrationCommit": int_oid,
                        "canonicalHead": head_oid,
                        "aheadCount": conflict.ahead_count,
                        "overlappingPaths": conflict.overlapping_paths,
                        "reason": reason,
                        "advice": receipt.get("advice").cloned().unwrap_or(Value::Null),
                        "canonicalSynced": false,
                    }))
                } else {
                    Ok(json!({
                        "status": "refused",
                        "integrationRef": integration_ref,
                        "integrationCommit": int_oid,
                        "canonicalHead": head_oid,
                        "aheadCount": ahead_count,
                        "overlappingPaths": paths,
                        "paths": receipt.get("paths").cloned().unwrap_or_else(|| json!([])),
                        "reason": reason,
                        "advice": receipt.get("advice").cloned().unwrap_or(Value::Null),
                        "canonicalSynced": false,
                    }))
                }
            }
            _ => Ok(receipt),
        },
        Err(err) => Err(err),
    }
}

/// Inspect all `refs/heads/tofu/integration/*` branches in `repo_root` that are
/// ahead of `HEAD`, with zero working-tree mutation.
pub fn list_ahead_integration_refs(repo_root: &Path) -> ProjectResult<Vec<Value>> {
    let env: HashMap<String, String> = std::env::vars().collect();
    list_ahead_integration_refs_with_env(repo_root, &env)
}

pub fn list_ahead_integration_refs_with_env(
    repo_root: &Path,
    env: &HashMap<String, String>,
) -> ProjectResult<Vec<Value>> {
    let top = resolve_repo_top(repo_root, env)?;
    let refs_raw = cl_git(
        &top,
        &[
            "for-each-ref",
            "--format=%(refname)\t%(objectname)",
            INTEGRATION_REF_PREFIX,
        ],
        env,
        &[],
        None,
        true,
    )?
    .stdout_str();
    if refs_raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let head_oid = cl_rev(&top, "HEAD", env)?;
    if head_oid.is_empty() {
        return Ok(Vec::new());
    }
    let mut dirty_paths: Option<BTreeSet<String>> = None;
    let mut ahead = Vec::new();
    for line in refs_raw.lines() {
        let Some((refname, oid)) = line.split_once('\t') else {
            continue;
        };
        let refname = refname.trim();
        let oid = oid.trim();
        if refname.is_empty() || oid.is_empty() || oid == head_oid {
            continue;
        }
        if bl_is_ancestor(&top, oid, &head_oid, env)? {
            continue;
        }
        let ahead_count = rev_list_ahead_count(&top, &head_oid, oid, env)?;
        if ahead_count == 0 {
            continue;
        }
        let dirty =
            dirty_paths.get_or_insert_with(|| canonical_dirty_paths(&top, env).unwrap_or_default());
        let changed_paths = diff_changed_paths(&top, &head_oid, oid, env).unwrap_or_default();
        let overlap: Vec<String> = changed_paths
            .iter()
            .filter(|p| dirty.contains(*p))
            .cloned()
            .collect();
        ahead.push(json!({
            "integrationRef": refname,
            "integrationCommit": oid,
            "canonicalHead": head_oid,
            "aheadCount": ahead_count,
            "changedPaths": changed_paths,
            "canonicalOverlapPaths": overlap,
        }));
    }
    Ok(ahead)
}

/// Fast single-pass read of `(total_integration_ahead_commits, checkout_is_dirty)`
/// for Attention Center health reporting. Avoids the duplicate `git status`,
/// redundant `rev-parse --show-toplevel`, `merge-base --is-ancestor`, and
/// `diff --name-only` invocations that full `list_ahead_integration_refs` pays
/// when only the aggregate ahead count and dirty boolean are needed.
pub fn inspect_repo_integration_ahead_and_dirty(repo_root: &Path) -> (usize, bool) {
    if !repo_root.is_dir() || !repo_root.join(".git").exists() {
        return (0, false);
    }
    let (ahead, dirty) = std::thread::scope(|scope| {
        let status_handle = scope.spawn(|| {
            match Command::new("git")
                .arg("-C")
                .arg(repo_root)
                .args(["status", "--porcelain=v1", "-z", "--untracked-files=normal"])
                .output()
            {
                Ok(out) if out.status.success() => !out.stdout.is_empty(),
                _ => false,
            }
        });
        let ahead = match Command::new("git")
            .arg("-C")
            .arg(repo_root)
            .args([
                "for-each-ref",
                "--format=%(objectname)",
                INTEGRATION_REF_PREFIX,
            ])
            .output()
        {
            Ok(out) if out.status.success() => {
                let text = String::from_utf8_lossy(&out.stdout);
                let oids: Vec<&str> = text
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                if oids.is_empty() {
                    0usize
                } else {
                    let head_oid = Command::new("git")
                        .arg("-C")
                        .arg(repo_root)
                        .args(["rev-parse", "--verify", "HEAD"])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                        .unwrap_or_default();
                    if head_oid.is_empty() {
                        0usize
                    } else {
                        let mut cache: HashMap<&str, usize> = HashMap::new();
                        let mut total = 0usize;
                        for oid in oids {
                            if oid == head_oid {
                                continue;
                            }
                            let count = *cache.entry(oid).or_insert_with(|| {
                                let range = format!("{head_oid}..{oid}");
                                Command::new("git")
                                    .arg("-C")
                                    .arg(repo_root)
                                    .args(["rev-list", "--count", &range])
                                    .output()
                                    .ok()
                                    .filter(|o| o.status.success())
                                    .and_then(|o| {
                                        String::from_utf8_lossy(&o.stdout)
                                            .trim()
                                            .parse::<usize>()
                                            .ok()
                                    })
                                    .unwrap_or(0)
                            });
                            total = total.saturating_add(count);
                        }
                        total
                    }
                }
            }
            _ => 0usize,
        };
        let dirty = status_handle.join().unwrap_or(false);
        (ahead, dirty)
    });
    (ahead, dirty)
}

/// Synthesize an ephemeral ref-free multi-parent merge commit combining
/// `base_ref` with all `commit_oids` in memory via `git merge-tree --write-tree`
/// + `git commit-tree` without mutating any working tree or ref.
///
/// Returns `{ "status": "ok", "commit": "<sha>", "tree": "<tree_sha>", "parents": [...] }`
/// on clean merge, or `{ "status": "conflict", "conflictingCommit": "<oid>", "paths": [...], "reason": ... }`
/// on a true textual merge conflict.
pub fn synthesize_multi_parent_merge_commit(
    repo_root: &Path,
    base_ref: &str,
    commit_oids: &[String],
) -> ProjectResult<Value> {
    let env: HashMap<String, String> = std::env::vars().collect();
    synthesize_multi_parent_merge_commit_with_env(repo_root, base_ref, commit_oids, &env)
}

pub fn synthesize_multi_parent_merge_commit_with_env(
    repo_root: &Path,
    base_ref: &str,
    commit_oids: &[String],
    env: &HashMap<String, String>,
) -> ProjectResult<Value> {
    let top = resolve_repo_top(repo_root, env)?;
    let top_str = top.to_string_lossy().into_owned();
    let base_oid = cl_rev(&top, base_ref, env)?;
    if base_oid.is_empty() {
        return Err(landing_err(format!(
            "cannot resolve base ref {base_ref:?} in {}",
            top.display()
        )));
    }
    let mut resolved_commits: Vec<String> = Vec::new();
    for raw in commit_oids {
        let oid = cl_rev(&top, raw.trim(), env)?;
        if oid.is_empty() {
            return Err(landing_err(format!(
                "cannot resolve prerequisite commit {raw:?} in {}",
                top.display()
            )));
        }
        if oid != base_oid && !resolved_commits.contains(&oid) {
            resolved_commits.push(oid);
        }
    }
    if resolved_commits.is_empty() {
        let tree = cl_git(
            &top,
            &["rev-parse", &format!("{base_oid}^{{tree}}")],
            env,
            &[],
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        return Ok(json!({
            "status": "ok",
            "commit": base_oid,
            "tree": tree,
            "parents": [base_oid],
        }));
    }
    if resolved_commits.len() == 1 {
        let only = &resolved_commits[0];
        let tree = cl_git(
            &top,
            &["rev-parse", &format!("{only}^{{tree}}")],
            env,
            &[],
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
        return Ok(json!({
            "status": "ok",
            "commit": only,
            "tree": tree,
            "parents": [only],
        }));
    }

    let mut acc_commit = base_oid.clone();
    let mut final_tree = String::new();
    for oid in &resolved_commits {
        if bl_is_ancestor(&top, oid, &acc_commit, env)? {
            continue;
        }
        let merged = bl_merge_tree_in_memory_rust(&top_str, &acc_commit, oid, env)?;
        if merged.get("status").and_then(Value::as_str) != Some("ok") {
            return Ok(json!({
                "status": "conflict",
                "conflictingCommit": oid,
                "paths": merged.get("paths").cloned().unwrap_or_else(|| json!([])),
                "reason": merged
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("prerequisite commits conflict"),
            }));
        }
        let tree = merged
            .get("tree")
            .and_then(Value::as_str)
            .ok_or_else(|| landing_err("merge-tree returned ok without a tree OID"))?
            .to_owned();
        acc_commit = commit_tree_with_parents(
            &top,
            &tree,
            &[&acc_commit, oid],
            "chore(worker): combine prerequisite commit",
            env,
        )?;
        final_tree = tree;
    }
    if final_tree.is_empty() {
        final_tree = cl_git(
            &top,
            &["rev-parse", &format!("{acc_commit}^{{tree}}")],
            env,
            &[],
            None,
            true,
        )?
        .stdout_str()
        .trim()
        .to_owned();
    }

    let mut parent_refs: Vec<&str> = Vec::with_capacity(1 + resolved_commits.len());
    parent_refs.push(base_oid.as_str());
    for oid in &resolved_commits {
        parent_refs.push(oid.as_str());
    }
    let combined = commit_tree_with_parents(
        &top,
        &final_tree,
        &parent_refs,
        &format!(
            "chore(worker): ephemeral prerequisite merge ({} parents)",
            resolved_commits.len()
        ),
        env,
    )?;
    Ok(json!({
        "status": "ok",
        "commit": combined,
        "tree": final_tree,
        "parents": parent_refs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_replies_preserve_binary_bytes_and_reject_partial_or_unexpected_blobs() {
        let raw = b"a blob 3\n\0\n\xff\nb blob 0\n\n";
        assert_eq!(
            parse_blob_batch(raw, &["a", "b"]).unwrap(),
            [&b"\0\n\xff"[..], &[]]
        );
        assert!(parse_blob_batch(raw, &["b", "a"]).is_err());
        assert!(parse_blob_batch(raw, &["a"]).is_err());
        assert!(parse_blob_batch(&raw[..raw.len() - 1], &["a", "b"]).is_err());
        assert!(parse_blob_batch(b"a missing\n", &["a"]).is_err());
    }

    fn git_run(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn generated_integration_families_roots_commands_and_conflicts_classified() {
        assert_eq!(
            gi_output_family("frontend/src/i18n/contract.generated.ts"),
            Some("i18n")
        );
        assert_eq!(gi_output_family("packages/tofu-project/src/lib.rs"), None);
        assert!(gi_vite_graph_path("static/vite"));
        assert!(gi_vite_graph_path("static/vite/assets/app.js"));
        assert!(!gi_vite_graph_path("static/vite2/app.js"));

        let affected = gi_affected_families(&[
            "frontend/src/i18n/locales/en.json".into(),
            "frontend/src/runtime/sections/chat.js".into(),
            "frontend/src/styles/application/main.css".into(),
            "README.md".into(),
        ]);
        assert_eq!(affected, vec!["i18n", "runtime", "styles"]);

        let roots = gi_family_roots(&["i18n".into()]).unwrap();
        assert!(roots.iter().any(|r| r.contains("i18n")), "{roots:?}");

        let bad_fam = gi_family_roots(&["nonexistent_family".into()]).unwrap_err();
        assert_eq!(
            bad_fam,
            ProjectError::Key("unknown generated family: nonexistent_family".into())
        );

        let check_cmd = gi_command("i18n", true, "python3").unwrap();
        assert_eq!(check_cmd[0], "node");
        assert_eq!(check_cmd[2], "--check");
        let write_cmd = gi_command("i18n", false, "python3").unwrap();
        assert_eq!(write_cmd[2], "--write");
        assert!(matches!(
            gi_command("bogus", true, "python3"),
            Err(ProjectError::Key(ref m)) if m.contains("bogus")
        ));
    }

    #[test]
    fn bl_fast_forward_and_in_memory_merge_tree_and_checkpoint_in_temp_repo() {
        let dir = TempDirGuard::new("landing-engine-unit-").unwrap();
        let root = dir.path();
        git_run(root, &["init", "-b", "main"]);
        git_run(root, &["config", "user.name", "Test"]);
        git_run(root, &["config", "user.email", "test@example.test"]);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        git_run(root, &["add", "base.txt"]);
        git_run(root, &["commit", "-m", "base"]);
        let base_sha = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "-b", "feat"]);
        fs::write(root.join("feat.txt"), "feat\n").unwrap();
        git_run(root, &["add", "feat.txt"]);
        git_run(root, &["commit", "-m", "feat"]);
        let feat_sha = git_run(root, &["rev-parse", "HEAD"]);

        let env: HashMap<String, String> = std::env::vars().collect();
        // Clean worktree checkpoint returns ready without writing tofu-merge-queue.json
        let cp = verify_worktree_checkpoint(root, "worker-1", None, &env).unwrap();
        assert_eq!(cp["status"], "checkpointed");
        assert_eq!(cp["state"], "ready");
        assert_eq!(cp["branch"], "feat");
        assert_eq!(cp["sourceTip"], feat_sha);
        assert!(!root.join(".git/tofu-merge-queue.json").exists());

        // Dirty worktree checkpoint refuses cleanly naming the dirty path
        fs::write(root.join("dirty.tmp"), "uncommitted\n").unwrap();
        let dirty_err = verify_worktree_checkpoint(root, "worker-1", None, &env).unwrap_err();
        assert!(dirty_err.to_string().contains("dirty.tmp"), "{dirty_err}");
        fs::remove_file(root.join("dirty.tmp")).unwrap();

        git_run(root, &["checkout", "main"]);
        let top_s = root.to_str().unwrap();

        // main -> feat is fast-forwardable
        let ff = bl_fast_forward_check_rust(top_s, &base_sha, &feat_sha, "refs/heads/main", &env)
            .unwrap();
        assert_eq!(ff["status"], "ff", "{ff}");
        assert!(ff["tree"].as_str().unwrap().len() == 40);

        // Diverge main with a disjoint change -> not_ff, but clean in-memory merge-tree
        fs::write(root.join("main.txt"), "main\n").unwrap();
        git_run(root, &["add", "main.txt"]);
        git_run(root, &["commit", "-m", "main diverge"]);
        let main_sha = git_run(root, &["rev-parse", "HEAD"]);

        let not_ff =
            bl_fast_forward_check_rust(top_s, &main_sha, &feat_sha, "refs/heads/main", &env)
                .unwrap();
        assert_eq!(not_ff["status"], "not_ff");

        let merged = bl_merge_tree_in_memory_rust(top_s, &main_sha, &feat_sha, &env).unwrap();
        assert_eq!(merged["status"], "ok", "{merged}");
        assert!(merged["tree"].as_str().unwrap().len() == 40);

        // Now create a conflicting branch modifying base.txt AND a generated output path
        // -> must return standard "refused" (never retired Python-era "need_generated").
        git_run(root, &["checkout", "-b", "conflict-b", &base_sha]);
        fs::write(root.join("base.txt"), "branch-edit\n").unwrap();
        fs::create_dir_all(root.join("frontend/src/i18n")).unwrap();
        fs::write(
            root.join("frontend/src/i18n/contract.generated.ts"),
            "export const v = 'branch';\n",
        )
        .unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "conflict branch"]);
        let conflict_sha = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "main"]);
        fs::write(root.join("base.txt"), "main-edit\n").unwrap();
        fs::create_dir_all(root.join("frontend/src/i18n")).unwrap();
        fs::write(
            root.join("frontend/src/i18n/contract.generated.ts"),
            "export const v = 'main';\n",
        )
        .unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "main edit"]);
        let main_conflict_sha = git_run(root, &["rev-parse", "HEAD"]);

        let conflicted =
            bl_merge_tree_in_memory_rust(top_s, &main_conflict_sha, &conflict_sha, &env).unwrap();
        assert_eq!(conflicted["status"], "refused", "{conflicted}");
        assert!(
            conflicted["reason"]
                .as_str()
                .unwrap()
                .contains("conflicts with the current branch"),
            "{conflicted}"
        );
        assert!(
            conflicted["paths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p == "base.txt"),
            "{conflicted}"
        );
    }

    #[test]
    fn two_tier_integration_ref_lands_with_dirty_overlapping_canonical_and_syncs_safely() {
        let dir = TempDirGuard::new("landing-two-tier-").unwrap();
        let root = dir.path();
        git_run(root, &["init", "-b", "main"]);
        git_run(root, &["config", "user.name", "Test"]);
        git_run(root, &["config", "user.email", "test@example.test"]);
        fs::write(root.join("shared.txt"), "base line\n").unwrap();
        fs::write(root.join("other.txt"), "other\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "initial"]);
        let base_sha = git_run(root, &["rev-parse", "HEAD"]);

        // Worker 1 edits shared.txt on its branch.
        git_run(root, &["checkout", "-b", "worker/asgn-w1"]);
        fs::write(root.join("shared.txt"), "worker 1 change\n").unwrap();
        fs::write(root.join("w1.txt"), "from w1\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "w1 commit"]);
        let w1_sha = git_run(root, &["rev-parse", "HEAD"]);

        // Worker 2 edits a disjoint file from base.
        git_run(root, &["checkout", "-b", "worker/asgn-w2", &base_sha]);
        fs::write(root.join("w2.txt"), "from w2\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "w2 commit"]);
        let w2_sha = git_run(root, &["rev-parse", "HEAD"]);

        // Canonical checkout goes back to main and has dirty overlapping edits on shared.txt!
        git_run(root, &["checkout", "main"]);
        fs::write(root.join("shared.txt"), "human dirty local edit\n").unwrap();

        // Layer 1 lands worker 1 cleanly onto refs/heads/tofu/integration/main without touching working files.
        let r1 = land_to_integration_ref(root, "worker/asgn-w1", "").unwrap();
        assert_eq!(r1["status"], json!("landed_integration"), "{r1}");
        assert_eq!(
            r1["integrationRef"],
            json!("refs/heads/tofu/integration/main")
        );
        assert_eq!(r1["canonicalSynced"], json!(false));
        assert_eq!(r1["canonicalOverlapPaths"], json!(["shared.txt"]));
        let merge1 = r1["mergeCommit"].as_str().unwrap().to_owned();
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "human dirty local edit\n",
            "canonical dirty working file must never be mutated by Layer 1"
        );
        assert_eq!(git_run(root, &["rev-parse", "HEAD"]), base_sha);

        // Layer 1 stacks worker 2 cleanly onto the same integration ref!
        let r2 = land_to_integration_ref(root, "worker/asgn-w2", "").unwrap();
        assert_eq!(r2["status"], json!("landed_integration"), "{r2}");
        let merge2 = r2["mergeCommit"].as_str().unwrap().to_owned();
        assert_ne!(merge2, merge1);
        assert!(git_run(root, &["merge-base", "--is-ancestor", &w1_sha, &merge2]).is_empty());
        assert!(git_run(root, &["merge-base", "--is-ancestor", &w2_sha, &merge2]).is_empty());

        // list_ahead_integration_refs detects the unlanded integration ref ahead of HEAD.
        let ahead = list_ahead_integration_refs(root).unwrap();
        assert_eq!(ahead.len(), 1, "{ahead:?}");
        assert_eq!(
            ahead[0]["integrationRef"],
            json!("refs/heads/tofu/integration/main")
        );
        assert!(ahead[0]["aheadCount"].as_u64().unwrap() >= 2);
        assert_eq!(ahead[0]["canonicalOverlapPaths"], json!(["shared.txt"]));

        // Layer 2 sync detects overlapping dirty edit and returns structured CheckoutConflict without touching working files!
        let conflict = sync_integration_ref_to_checkout(root, "").unwrap();
        assert_eq!(conflict["status"], json!("checkout_conflict"), "{conflict}");
        assert_eq!(conflict["kind"], json!("CheckoutConflict"));
        assert_eq!(conflict["overlappingPaths"], json!(["shared.txt"]));
        assert_eq!(
            conflict["integrationRef"],
            json!("refs/heads/tofu/integration/main")
        );
        assert!(conflict["aheadCount"].as_u64().unwrap() >= 2);
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "human dirty local edit\n"
        );

        // Once the overlapping edit is cleared (keeping an unrelated dirty edit on other.txt), Layer 2 syncs cleanly!
        git_run(root, &["checkout", "--", "shared.txt"]);
        fs::write(root.join("other.txt"), "unrelated human edit\n").unwrap();
        let synced = sync_integration_ref_to_checkout(root, "").unwrap();
        assert_eq!(synced["status"], json!("synced"), "{synced}");
        assert_eq!(synced["canonicalSynced"], json!(true));
        assert_eq!(synced["aheadCount"], json!(0));
        assert_eq!(
            fs::read_to_string(root.join("shared.txt")).unwrap(),
            "worker 1 change\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("w1.txt")).unwrap(),
            "from w1\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("w2.txt")).unwrap(),
            "from w2\n"
        );
        assert_eq!(
            fs::read_to_string(root.join("other.txt")).unwrap(),
            "unrelated human edit\n",
            "non-overlapping dirty local edit must be preserved"
        );
        assert!(list_ahead_integration_refs(root).unwrap().is_empty());
    }

    #[test]
    fn synthesize_multi_parent_merge_commit_combines_disjoint_prereqs_and_flags_conflicts() {
        let dir = TempDirGuard::new("landing-multi-prereq-").unwrap();
        let root = dir.path();
        git_run(root, &["init", "-b", "main"]);
        git_run(root, &["config", "user.name", "Test"]);
        git_run(root, &["config", "user.email", "test@example.test"]);
        fs::write(root.join("common.txt"), "base\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "base"]);
        let base_sha = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "-b", "p1", &base_sha]);
        fs::write(root.join("a.txt"), "from p1\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "p1"]);
        let p1 = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "-b", "p2", &base_sha]);
        fs::write(root.join("b.txt"), "from p2\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "p2"]);
        let p2 = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "-b", "p3", &base_sha]);
        fs::write(root.join("common.txt"), "p3 edit\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "p3"]);
        let p3 = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "-b", "p4", &base_sha]);
        fs::write(root.join("common.txt"), "p4 conflicting edit\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "p4"]);
        let p4 = git_run(root, &["rev-parse", "HEAD"]);

        git_run(root, &["checkout", "main"]);

        // Disjoint prereqs p1 + p2 merge cleanly into a multi-parent commit without mutating checkout!
        let combined =
            synthesize_multi_parent_merge_commit(root, "HEAD", &[p1.clone(), p2.clone()]).unwrap();
        assert_eq!(combined["status"], json!("ok"), "{combined}");
        let sha = combined["commit"].as_str().unwrap();
        assert_eq!(git_run(root, &["show", &format!("{sha}:a.txt")]), "from p1");
        assert_eq!(git_run(root, &["show", &format!("{sha}:b.txt")]), "from p2");
        assert_eq!(git_run(root, &["rev-parse", "HEAD"]), base_sha);
        assert!(!root.join("a.txt").exists());
        assert!(!root.join("b.txt").exists());

        // Conflicting prereqs p3 + p4 report typed conflict cleanly!
        let conflict = synthesize_multi_parent_merge_commit(root, "HEAD", &[p3, p4]).unwrap();
        assert_eq!(conflict["status"], json!("conflict"), "{conflict}");
        assert_eq!(conflict["paths"], json!(["common.txt"]));
    }

    #[test]
    fn inspect_repo_integration_ahead_and_dirty_matches_clean_dirty_and_ahead_states() {
        let dir = TempDirGuard::new("inspect-ahead-dirty-").unwrap();
        let root = dir.path();
        git_run(root, &["init", "-b", "main"]);
        git_run(root, &["config", "user.name", "Test"]);
        git_run(root, &["config", "user.email", "test@example.test"]);
        fs::write(root.join("base.txt"), "base\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "base"]);

        // Clean repo with no integration refs -> (0, false) via fast path.
        assert_eq!(inspect_repo_integration_ahead_and_dirty(root), (0, false));
        assert!(list_ahead_integration_refs(root).unwrap().is_empty());

        // Dirty checkout with no integration refs -> (0, true).
        fs::write(root.join("base.txt"), "dirty\n").unwrap();
        assert_eq!(inspect_repo_integration_ahead_and_dirty(root), (0, true));

        // Create a worker branch and land it to the integration ref while checkout is dirty.
        git_run(root, &["checkout", "--", "base.txt"]);
        git_run(root, &["checkout", "-b", "worker/w1"]);
        fs::write(root.join("w1.txt"), "w1\n").unwrap();
        git_run(root, &["add", "."]);
        git_run(root, &["commit", "-m", "w1"]);
        git_run(root, &["checkout", "main"]);
        let r1 = land_to_integration_ref(root, "worker/w1", "").unwrap();
        assert_eq!(r1["status"], json!("landed_integration"), "{r1}");

        // Clean checkout with integration ref ahead -> (>0, false).
        let (ahead_clean, dirty_clean) = inspect_repo_integration_ahead_and_dirty(root);
        assert!(ahead_clean >= 1, "expected ahead >= 1, got {ahead_clean}");
        assert!(!dirty_clean);

        // Dirty checkout with integration ref ahead -> (>0, true).
        fs::write(root.join("untracked.txt"), "local\n").unwrap();
        let (ahead_dirty, dirty_dirty) = inspect_repo_integration_ahead_and_dirty(root);
        assert_eq!(ahead_dirty, ahead_clean);
        assert!(dirty_dirty);
    }
}
