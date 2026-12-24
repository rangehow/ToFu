//! Native Rust handlers for self-update check and apply
//! (`GET /api/v4/update/check`, `POST /api/v4/update/apply`,
//! mirroring `packages/tofu-front-rs/host/src/routes` + `lib/self_update/`).
//!
//! The check reports the **revision this process loaded** (manager-embedded
//! compile-time identity, then `TOFU_RUNTIME_SOURCE_REVISION`) against the
//! same upstream the apply path fast-forwards: the git checkout's upstream
//! `VERSION` and commit, or the newest GitHub release tag for the official
//! repository / non-git installs. A git upstream is read from the local
//! tracking ref immediately and refreshed in the background, so a page load
//! never waits for the network. Payload keys intentionally stay in the
//! established snake_case wire shape consumed by
//! `frontend/src/runtime/sections/update.js`; camelCase observation helpers
//! stay internal.
//!
//! Apply performs an explicit `fetch` then `merge --ff-only`, and restores only
//! generated tracked output (`static/vite/`) that the incoming revision also
//! changes. Runtime/user state and generated output never block a source
//! update; tracked source edits always do.

use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::http_client::request_bytes;
use crate::routes::update_release;
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_conflict,
    v4_forbidden, v4_json_response, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use regex::Regex;
use ring::digest::{Context as DigestContext, SHA256};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Duration;
#[cfg(test)]
use std::time::Instant;
use tofu_core_utils::runtime_layout::{
    classify_working_tree_path, WorkingTreeClass, GENERATED_OUTPUT_PREFIXES,
};
use tofu_core_utils::self_update::{parse_semver, ReleaseChannel};

const UPDATE_CACHE_TTL_SECS: f64 = 300.0;
const DEFAULT_UPDATE_REPO: &str = "rangehow/ToFu";
const GIT_TIMEOUT_SECS: u64 = 120;
const GITHUB_TIMEOUT_SECS: u64 = 10;
const GITHUB_TAGS_MAX_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const VERSION_READ_TIMEOUT_SECS: u64 = 10;
const SOURCE_IDENTITY_ENV: &str = "TOFU_SERVER_SOURCE_REVISION";
const RUNTIME_IDENTITY_ENV: &str = "TOFU_RUNTIME_SOURCE_REVISION";

/// Exact upstream lookup cache. Local checkout/running-revision observations
/// are always recomputed: Git is cheap here, and a stale local answer would
/// hide a commit that landed seconds ago.
#[derive(Clone)]
struct CachedLatest {
    checked_at: f64,
    key: String,
    latest: LatestVersion,
}

fn update_check_cache() -> &'static Mutex<Option<CachedLatest>> {
    static CACHE: OnceLock<Mutex<Option<CachedLatest>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn update_running_lock() -> &'static Mutex<Option<String>> {
    static RUNNING: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    RUNNING.get_or_init(|| Mutex::new(None))
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/update/apply"
}

#[derive(Clone, Debug, Default)]
struct GitState {
    is_git: bool,
    head: String,
    branch: String,
    upstream_remote: String,
    upstream_branch: String,
    upstream: String,
    remote_url: String,
    dirty: bool,
    blocking: Vec<String>,
    runtime_changes: i64,
    generated_changes: i64,
}

/// Source identity this process actually loaded. A manager-managed source
/// restart embeds the committed revision at build time; a manually built
/// binary falls back to a boot-frozen checkout fingerprint.
#[derive(Clone, Debug, Default)]
struct SourceIdentity {
    revision: Option<String>,
    head: Option<String>,
    dirty: Option<bool>,
    digest: Option<String>,
}

/// Boot-frozen source identity once its background capture lands. `None`
/// means capture is pending (or never ran): readers report the env-provided
/// revision only and must not latch that pending state over a later capture.
static BOOT_SOURCE: RwLock<Option<SourceIdentity>> = RwLock::new(None);
static BOOT_SOURCE_CAPTURE_STARTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug)]
struct LatestVersion {
    tag: String,
    version: String,
    /// Exact upstream commit when the update source is a Git upstream. GitHub
    /// release tags carry no local commit, so this stays None there.
    commit: Option<String>,
}

#[derive(Clone, Debug)]
struct UpdateFailure {
    kind: &'static str,
    detail: String,
}

#[derive(Clone, Debug, Default)]
struct UpstreamRelation {
    behind: i64,
    running_is_ancestor: bool,
    checkout_is_ancestor: bool,
}

struct AppliedUpdate {
    changed: bool,
    needs_restart: bool,
    new_version: String,
    old_commit: String,
    new_commit: String,
    detail: String,
}

fn failure_message(kind: &str) -> &'static str {
    match kind {
        "network" => "Could not reach the update source (network/connection error).",
        "rate_limited" => "The update source rate-limited the check. Try again in a few minutes.",
        "http" => "The update source returned an unexpected response.",
        "parse" => "The update source returned an unreadable version.",
        "no_tags" => "The update repository has no released versions yet.",
        _ => "Could not determine the latest version.",
    }
}

fn truncate_detail(text: &str) -> String {
    text.trim().chars().take(300).collect()
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn update_repo() -> String {
    env_non_empty("TOFU_UPDATE_REPO").unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_owned())
}

fn repo_override_set() -> bool {
    env_non_empty("TOFU_UPDATE_REPO").is_some()
}

fn format_version(version: (u64, u64, u64)) -> String {
    format!("{}.{}.{}", version.0, version.1, version.2)
}

fn run_git(repo: &Path, args: &[&str]) -> Option<String> {
    let output = run_git_with_timeout(repo, args, Duration::from_secs(VERSION_READ_TIMEOUT_SECS))?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Preserve leading porcelain status columns; only the trailing newline is
/// insignificant. `git status --porcelain` uses a leading space for unstaged
/// edits, so trimming the whole output would shift every path by one byte.
fn run_git_raw(repo: &Path, args: &[&str]) -> Option<String> {
    let output = run_git_with_timeout(repo, args, Duration::from_secs(GIT_TIMEOUT_SECS))?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .trim_end_matches(['\n', '\r'])
            .to_owned(),
    )
}

/// Run `command` with `stdin` detached (`Stdio::null()`), a hard wall-clock
/// `timeout`, process-group termination + bounded reap on timeout, and
/// concurrent stdout/stderr draining capped at `max_stream_bytes` per stream
/// (discarding excess bytes until EOF so chatty children cannot deadlock on a
/// full OS pipe buffer).
pub(crate) fn run_command_bounded_with_cap(
    command: &mut Command,
    timeout: Duration,
    max_stream_bytes: usize,
    context: &str,
) -> Option<std::process::Output> {
    command.stdin(Stdio::null());
    let output = tofu_paper::build_runner::toolchain::run_command_bounded(
        command,
        timeout,
        max_stream_bytes,
        context,
    )
    .ok()?;
    Some(std::process::Output {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

pub(crate) fn run_command_bounded(
    command: &mut Command,
    timeout: Duration,
    context: &str,
) -> Option<std::process::Output> {
    run_command_bounded_with_cap(command, timeout, crate::MAX_NATIVE_JSON_BODY_BYTES, context)
}

fn run_git_with_timeout(
    repo: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<std::process::Output> {
    let mut command = Command::new("git");
    command.arg("-C").arg(repo).args(args);
    run_command_bounded(&mut command, timeout, "routes::update::git")
}

/// Git pathspecs that remove generated tracked output from source identity and
/// source-dirty checks. The build graph is reproducible and every frontend
/// build rewrites it; it must never masquerade as an operator code edit.
fn generated_pathspec_excludes() -> Vec<String> {
    GENERATED_OUTPUT_PREFIXES
        .iter()
        .map(|prefix| {
            if prefix.ends_with('/') {
                format!(":(exclude){prefix}**")
            } else {
                format!(":(exclude){prefix}*")
            }
        })
        .collect()
}

fn is_git_oid(value: &str) -> bool {
    value.len() >= 7 && value.len() <= 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Short display form of a full object id; non-oids are returned unchanged.
fn short_oid(value: &str) -> String {
    if is_git_oid(value) {
        value.chars().take(12).collect()
    } else {
        value.to_owned()
    }
}

/// Revision this process was launched from. Passed at runtime by
/// `tofu-manager` via `TOFU_RUNTIME_SOURCE_REVISION` (or explicitly via
/// `TOFU_SERVER_SOURCE_REVISION`). Avoids compile-time `option_env!` so
/// unrelated commits never bust Cargo's fingerprint for `tofu-front-host`.
fn running_revision() -> Option<String> {
    [
        std::env::var(SOURCE_IDENTITY_ENV).ok(),
        std::env::var(RUNTIME_IDENTITY_ENV).ok(),
    ]
    .into_iter()
    .flatten()
    .map(|value| value.trim().to_owned())
    .find(|value| is_git_oid(value))
}

fn source_diff_bytes(repo: &Path) -> Option<Vec<u8>> {
    let mut args: Vec<String> = vec!["diff".into(), "HEAD".into(), "--".into(), ".".into()];
    args.extend(generated_pathspec_excludes());
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git_with_timeout(repo, &refs, Duration::from_secs(GIT_TIMEOUT_SECS))
        .filter(|output| output.status.success())
        .map(|output| output.stdout)
}

fn digest_source(head: &str, diff: &[u8]) -> String {
    let mut context = DigestContext::new(&SHA256);
    context.update(head.as_bytes());
    context.update(b"\0");
    context.update(diff);
    hex::encode(context.finish().as_ref())
}

fn observe_source_identity(repo: &Path) -> SourceIdentity {
    let head = run_git_with_timeout(
        repo,
        &["rev-parse", "HEAD"],
        Duration::from_secs(GIT_TIMEOUT_SECS),
    )
    .filter(|output| output.status.success())
    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
    .filter(|value| is_git_oid(value));
    let diff = source_diff_bytes(repo);
    let dirty = diff.as_ref().map(|bytes| !bytes.is_empty());
    let digest = match (head.as_deref(), diff.as_deref()) {
        (Some(head), Some(diff)) => Some(digest_source(head, diff)),
        _ => None,
    };
    SourceIdentity {
        revision: running_revision(),
        head,
        dirty,
        digest,
    }
}

/// Freeze the loaded source identity at server startup. A serving process
/// that first reads it hours later would otherwise fingerprint whatever the
/// checkout moved to in the meantime.
///
/// The capture itself (`rev-parse` plus a full `git diff HEAD` digest) runs
/// on a spawned thread and never blocks the caller: composition calls this
/// before the listener binds, so a slow or hung git/FUSE checkout must not
/// take the freshly spawned worker's bind with it. Until the capture lands,
/// [`boot_source_identity`] reports the env-provided revision only.
pub fn capture_source_identity(project_root: &Path) {
    spawn_source_identity_capture(project_root.to_path_buf(), observe_source_identity);
}

fn spawn_source_identity_capture(
    project_root: PathBuf,
    observe: impl FnOnce(&Path) -> SourceIdentity + Send + 'static,
) {
    if BOOT_SOURCE_CAPTURE_STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("tofu-boot-source-identity".to_owned())
        .spawn(move || {
            let identity = observe(&project_root);
            store_boot_source(identity);
        });
    if spawned.is_err() {
        BOOT_SOURCE_CAPTURE_STARTED.store(false, Ordering::Release);
    }
}

fn store_boot_source(identity: SourceIdentity) {
    let mut slot = BOOT_SOURCE
        .write()
        .unwrap_or_else(|error| error.into_inner());
    *slot = Some(identity);
}

fn boot_source_identity() -> SourceIdentity {
    let captured = BOOT_SOURCE
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone();
    captured.unwrap_or_else(|| SourceIdentity {
        revision: running_revision(),
        ..SourceIdentity::default()
    })
}

struct TreeStatus {
    blocking: Vec<String>,
    runtime_changes: i64,
    generated_changes: i64,
}

fn parse_working_tree_status(stdout: &str) -> TreeStatus {
    let mut blocking = Vec::new();
    let mut runtime_changes = 0_i64;
    let mut generated_changes = 0_i64;
    for line in stdout.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let rest: String = line.chars().skip(3).collect();
        let mut path = rest.trim();
        if let Some((_, destination)) = path.split_once(" -> ") {
            path = destination.trim();
        }
        let path = path.trim_matches('"').replace('\\', "/");
        if path.is_empty() {
            continue;
        }
        match classify_working_tree_path(&path) {
            WorkingTreeClass::Runtime => runtime_changes += 1,
            WorkingTreeClass::Generated => generated_changes += 1,
            WorkingTreeClass::Source => {
                if !blocking.contains(&path) {
                    blocking.push(path);
                }
            }
        }
    }
    TreeStatus {
        blocking,
        runtime_changes,
        generated_changes,
    }
}

fn git_success(repo: &Path, args: &[&str]) -> bool {
    run_git_with_timeout(repo, args, Duration::from_secs(VERSION_READ_TIMEOUT_SECS))
        .is_some_and(|output| output.status.success())
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> bool {
    git_success(
        repo,
        &["merge-base", "--is-ancestor", "--", ancestor, descendant],
    )
}

fn count_commits(repo: &Path, range: &str) -> i64 {
    run_git(repo, &["rev-list", "--count", range])
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(0)
}

fn observe_upstream_relation(
    repo: &Path,
    running_revision: Option<&str>,
    checkout_head: &str,
    upstream_commit: &str,
) -> UpstreamRelation {
    let checkout_is_ancestor = is_ancestor(repo, checkout_head, upstream_commit);
    match running_revision.filter(|revision| is_git_oid(revision)) {
        Some(running) => UpstreamRelation {
            behind: count_commits(repo, &format!("{running}..{upstream_commit}")),
            running_is_ancestor: is_ancestor(repo, running, upstream_commit),
            checkout_is_ancestor,
        },
        None => UpstreamRelation {
            behind: count_commits(repo, &format!("{checkout_head}..{upstream_commit}")),
            running_is_ancestor: checkout_is_ancestor,
            checkout_is_ancestor,
        },
    }
}

fn current_branch_upstream(repo: &Path) -> Option<(String, String)> {
    let branch = run_git(repo, &["symbolic-ref", "--quiet", "HEAD"])?
        .strip_prefix("refs/heads/")?
        .to_owned();
    let remote = run_git(
        repo,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )?;
    let merge = run_git(
        repo,
        &["config", "--get", &format!("branch.{branch}.merge")],
    )?;
    let branch = merge
        .strip_prefix("refs/heads/")
        .unwrap_or(&merge)
        .to_owned();
    if remote.is_empty() || branch.is_empty() {
        return None;
    }
    Some((remote, branch))
}

/// Resolve the remote/branch the apply path fast-forwards from. Explicit
/// `TOFU_UPDATE_REMOTE`/`TOFU_UPDATE_BRANCH` win; a partial override still
/// fills the missing half from the current branch's upstream. Fallback stays
/// `origin/main`, matching `packages/tofu-core-utils/src`.
fn resolve_update_upstream(repo: &Path) -> (String, String) {
    let override_remote = env_non_empty("TOFU_UPDATE_REMOTE");
    let override_branch = env_non_empty("TOFU_UPDATE_BRANCH");
    let tracked = if override_remote.is_some() && override_branch.is_some() {
        None
    } else {
        current_branch_upstream(repo)
    };
    let remote = override_remote
        .or_else(|| tracked.as_ref().map(|(remote, _)| remote.clone()))
        .unwrap_or_else(|| "origin".to_owned());
    let branch = override_branch
        .or_else(|| tracked.map(|(_, branch)| branch))
        .unwrap_or_else(|| "main".to_owned());
    (remote, branch)
}

fn official_github_repo_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^(?:(?:https?|git|ssh|git\+ssh|ssh\+git)://(?:[^@/]+@)?github\.com(?::\d+)?/|(?:[^@/:]+@)?github\.com:/?)(?P<repo>[^/:]+/[^/]+?)(?:\.git)?/?$",
        )
        .expect("valid github repo url regex")
    })
}

fn is_official_github_url(url: &str, update_repo: &str) -> bool {
    official_github_repo_re()
        .captures(url.trim())
        .and_then(|caps| caps.name("repo"))
        .is_some_and(|repo| repo.as_str().eq_ignore_ascii_case(update_repo))
}

fn inspect_git_state(repo: &Path) -> GitState {
    let is_git = run_git(repo, &["rev-parse", "--git-dir"]).is_some();
    if !is_git {
        return GitState::default();
    }
    let head = run_git(repo, &["rev-parse", "HEAD"]).unwrap_or_default();
    let mut branch = run_git(repo, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();
    if branch == "HEAD" {
        branch.clear();
    }
    let (upstream_remote, upstream_branch) = resolve_update_upstream(repo);
    let remote_url =
        run_git(repo, &["ls-remote", "--get-url", &upstream_remote]).unwrap_or_default();
    let upstream = if upstream_remote.is_empty() || upstream_branch.is_empty() {
        String::new()
    } else {
        format!("{upstream_remote}/{upstream_branch}")
    };
    let status_out =
        run_git_raw(repo, &["status", "--porcelain", "--untracked-files=no"]).unwrap_or_default();
    let status = parse_working_tree_status(&status_out);
    GitState {
        is_git,
        head,
        branch,
        upstream_remote,
        upstream_branch,
        upstream,
        remote_url,
        dirty: !status.blocking.is_empty(),
        blocking: status.blocking,
        runtime_changes: status.runtime_changes,
        generated_changes: status.generated_changes,
    }
}

fn select_latest_release(
    status: u16,
    payload: &Value,
    update_repo: &str,
) -> Result<LatestVersion, UpdateFailure> {
    if status == 403 || status == 429 {
        return Err(UpdateFailure {
            kind: "rate_limited",
            detail: format!("HTTP {status} from https://api.github.com/repos/{update_repo}/tags"),
        });
    }
    if status != 200 {
        return Err(UpdateFailure {
            kind: "http",
            detail: format!("HTTP {status} from https://api.github.com/repos/{update_repo}/tags"),
        });
    }
    let mut best: Option<((u64, u64, u64), String)> = None;
    let entries = payload
        .as_array()
        .or_else(|| payload.get("tags").and_then(Value::as_array));
    if let Some(entries) = entries {
        for entry in entries {
            let Some(name) = entry
                .as_object()
                .and_then(|object| object.get("name"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let Some(parsed) = parse_semver(name) else {
                continue;
            };
            if best.as_ref().is_none_or(|(current, _)| parsed > *current) {
                best = Some((parsed, name.to_owned()));
            }
        }
    }
    match best {
        Some((version, tag)) => Ok(LatestVersion {
            tag,
            version: format_version(version),
            commit: None,
        }),
        None => Err(UpdateFailure {
            kind: "no_tags",
            detail: update_repo.to_owned(),
        }),
    }
}

async fn fetch_latest_release(update_repo: &str) -> Result<LatestVersion, UpdateFailure> {
    let url = format!("https://api.github.com/repos/{update_repo}/tags");
    let response = request_bytes(
        "GET",
        &url,
        &[
            (
                "Accept".to_owned(),
                "application/vnd.github+json".to_owned(),
            ),
            ("User-Agent".to_owned(), "tofu-update-check".to_owned()),
        ],
        None,
        GITHUB_TIMEOUT_SECS,
        true,
        GITHUB_TAGS_MAX_BYTES,
    )
    .await
    .map_err(|error| UpdateFailure {
        kind: "network",
        detail: truncate_detail(&error.detail),
    })?;
    if response.status != 200 {
        return select_latest_release(response.status, &Value::Null, update_repo);
    }
    let payload: Value = serde_json::from_slice(&response.body).map_err(|error| UpdateFailure {
        kind: "parse",
        detail: truncate_detail(&error.to_string()),
    })?;
    select_latest_release(response.status, &payload, update_repo)
}

fn fetch_upstream_latest(
    repo: &Path,
    remote: &str,
    branch: &str,
) -> Result<LatestVersion, UpdateFailure> {
    let fetched = run_git_with_timeout(
        repo,
        &["-c", "fetch.writeFetchHEAD=true", "fetch", remote, branch],
        Duration::from_secs(GIT_TIMEOUT_SECS),
    )
    .ok_or_else(|| UpdateFailure {
        kind: "network",
        detail: format!("git fetch {remote} {branch} failed or timed out"),
    })?;
    if !fetched.status.success() {
        let stderr = String::from_utf8_lossy(&fetched.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&fetched.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("git fetch {remote} {branch} exited {}", fetched.status)
        };
        return Err(UpdateFailure {
            kind: "network",
            detail: truncate_detail(&detail),
        });
    }
    let commit =
        run_git(repo, &["rev-parse", "--verify", "FETCH_HEAD"]).ok_or_else(|| UpdateFailure {
            kind: "network",
            detail: "FETCH_HEAD is unreadable after fetch".to_owned(),
        })?;
    if commit.is_empty() {
        return Err(UpdateFailure {
            kind: "network",
            detail: "FETCH_HEAD is unreadable after fetch".to_owned(),
        });
    }
    let spec = format!("{commit}:VERSION");
    let blob = run_git_with_timeout(
        repo,
        &["cat-file", "blob", &spec],
        Duration::from_secs(VERSION_READ_TIMEOUT_SECS),
    )
    .ok_or_else(|| UpdateFailure {
        kind: "no_tags",
        detail: format!("{remote} {branch}: commit {commit} has no VERSION file"),
    })?;
    if !blob.status.success() {
        return Err(UpdateFailure {
            kind: "no_tags",
            detail: format!("{remote} {branch}: commit {commit} has no VERSION file"),
        });
    }
    let text = String::from_utf8_lossy(&blob.stdout);
    let Some(parsed) = parse_semver(&text) else {
        return Err(UpdateFailure {
            kind: "parse",
            detail: format!(
                "{remote} {branch}: VERSION '{}' is not semver",
                truncate_detail(text.trim())
            ),
        });
    };
    Ok(LatestVersion {
        tag: commit.clone(),
        version: format_version(parsed),
        commit: Some(commit),
    })
}

async fn resolve_latest_version(
    repo: &Path,
    state: &GitState,
    update_repo: &str,
    repo_override: bool,
) -> Result<LatestVersion, UpdateFailure> {
    if state.is_git && !repo_override && !is_official_github_url(&state.remote_url, update_repo) {
        let repo = repo.to_owned();
        let remote = state.upstream_remote.clone();
        let branch = state.upstream_branch.clone();
        return crate::spawn_blocking(move || fetch_upstream_latest(&repo, &remote, &branch))
            .await
            .unwrap_or_else(|error| {
                Err(UpdateFailure {
                    kind: "network",
                    detail: truncate_detail(&error.to_string()),
                })
            });
    }
    fetch_latest_release(update_repo).await
}

fn code_pending_projection(loaded: &SourceIdentity, current: &SourceIdentity) -> Value {
    let loaded_head = loaded.revision.as_deref().or(loaded.head.as_deref());
    let pending = match (loaded.revision.as_deref(), current.head.as_deref()) {
        // A manager-managed source build is exactly one committed revision.
        // Uncommitted working-tree edits never enter that build, so only a
        // moved HEAD can be pending there.
        (Some(revision), Some(head)) => Some(revision != head),
        _ => match (loaded.digest.as_deref(), current.digest.as_deref()) {
            (Some(loaded), Some(disk)) => Some(loaded != disk),
            _ => None,
        },
    };
    json!({
        "pending": pending,
        "loaded_head": loaded_head.map(short_oid),
        "current_head": current.head.as_deref().map(short_oid),
        "dirty": current.dirty,
    })
}

fn update_availability(
    current_version: &str,
    state: &GitState,
    loaded: &SourceIdentity,
    latest: &LatestVersion,
    relation: &UpstreamRelation,
) -> (bool, i64, bool) {
    if let Some(upstream_commit) = latest.commit.as_deref() {
        let running = loaded
            .revision
            .as_deref()
            .filter(|revision| is_git_oid(revision))
            .or(loaded.head.as_deref());
        let available = match running {
            Some(running) => running != upstream_commit && relation.behind > 0,
            None => relation.behind > 0,
        };
        let can_apply = state.is_git
            && !state.dirty
            && available
            && relation.checkout_is_ancestor
            && state.head != upstream_commit;
        return (available, relation.behind, can_apply);
    }
    let available = match (parse_semver(current_version), parse_semver(&latest.version)) {
        (Some(current), Some(latest)) => latest > current,
        _ => false,
    };
    (available, 0, state.is_git && !state.dirty && available)
}

fn local_upstream_latest(
    repo: &Path,
    remote: &str,
    branch: &str,
) -> Result<LatestVersion, UpdateFailure> {
    let refname = format!("refs/remotes/{remote}/{branch}");
    let commit = run_git(repo, &["rev-parse", "--verify", &refname])
        .or_else(|| run_git(repo, &["rev-parse", "--verify", "FETCH_HEAD"]))
        .filter(|value| is_git_oid(value))
        .ok_or_else(|| UpdateFailure {
            kind: "network",
            detail: format!("no local tracking ref for {remote}/{branch}"),
        })?;
    let spec = format!("{commit}:VERSION");
    let blob = run_git_with_timeout(
        repo,
        &["cat-file", "blob", &spec],
        Duration::from_secs(VERSION_READ_TIMEOUT_SECS),
    )
    .filter(|output| output.status.success())
    .ok_or_else(|| UpdateFailure {
        kind: "no_tags",
        detail: format!("{remote} {branch}: commit {commit} has no VERSION file"),
    })?;
    let version =
        parse_semver(&String::from_utf8_lossy(&blob.stdout)).ok_or_else(|| UpdateFailure {
            kind: "parse",
            detail: format!("{remote} {branch}: VERSION is not semver"),
        })?;
    Ok(LatestVersion {
        tag: commit.clone(),
        version: format_version(version),
        commit: Some(commit),
    })
}

fn schedule_upstream_refresh(repo: PathBuf, remote: String, branch: String, key: String) {
    static IN_FLIGHT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    let in_flight = IN_FLIGHT.get_or_init(|| Mutex::new(None));
    if let Ok(mut guard) = in_flight.lock() {
        if guard.as_deref() == Some(key.as_str()) {
            return;
        }
        *guard = Some(key.clone());
    }
    let handle = tokio::runtime::Handle::try_current();
    let Ok(handle) = handle else {
        if let Ok(mut guard) = in_flight.lock() {
            *guard = None;
        }
        return;
    };
    let started_at = now_seconds();
    handle.spawn(async move {
        let fetched = crate::spawn_blocking(move || fetch_upstream_latest(&repo, &remote, &branch))
            .await
            .unwrap_or_else(|error| {
                Err(UpdateFailure {
                    kind: "network",
                    detail: truncate_detail(&error.to_string()),
                })
            });
        if let Ok(latest) = fetched {
            if let Ok(mut cache) = update_check_cache().lock() {
                let current = cache.as_ref();
                let stale_for_us =
                    current.is_none_or(|entry| entry.key == key && entry.checked_at < started_at);
                if stale_for_us {
                    *cache = Some(CachedLatest {
                        checked_at: now_seconds(),
                        key,
                        latest,
                    });
                }
            }
        }
        if let Ok(mut guard) = in_flight.lock() {
            *guard = None;
        }
    });
}

async fn cached_latest_version(
    repo: &Path,
    state: &GitState,
    update_repo: &str,
    repo_override: bool,
    force: bool,
) -> Result<LatestVersion, UpdateFailure> {
    let key = format!(
        "{}|{}|{}|{}|{}",
        update_repo, repo_override, state.remote_url, state.upstream_remote, state.upstream_branch
    );
    let uses_upstream =
        state.is_git && !repo_override && !is_official_github_url(&state.remote_url, update_repo);
    let cached = update_check_cache()
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().cloned())
        .filter(|cached| cached.key == key);
    if !force {
        if let Some(cached) = cached {
            let fresh = now_seconds() - cached.checked_at < UPDATE_CACHE_TTL_SECS;
            if !fresh && uses_upstream {
                schedule_upstream_refresh(
                    repo.to_path_buf(),
                    state.upstream_remote.clone(),
                    state.upstream_branch.clone(),
                    key,
                );
            }
            return Ok(cached.latest);
        }
    }
    if uses_upstream && !force {
        if let Ok(local) =
            local_upstream_latest(repo, &state.upstream_remote, &state.upstream_branch)
        {
            schedule_upstream_refresh(
                repo.to_path_buf(),
                state.upstream_remote.clone(),
                state.upstream_branch.clone(),
                key,
            );
            return Ok(local);
        }
    }
    let latest = resolve_latest_version(repo, state, update_repo, repo_override).await?;
    if let Ok(mut guard) = update_check_cache().lock() {
        *guard = Some(CachedLatest {
            checked_at: now_seconds(),
            key,
            latest: latest.clone(),
        });
    }
    Ok(latest)
}

fn prepared_runtime(project_root: &Path, checkout_head: &str, running_head: &str) -> Value {
    let path = project_root
        .join("target/tofu-managed-server")
        .join("generation.json");
    let prewarm = read_regular_nofollow_to_string_bounded(
        &project_root.join("data/server-manager-state.json"),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .ok()
    .and_then(|text| serde_json::from_str::<Value>(&text).ok())
    .and_then(|state| state.get("prewarm").cloned())
    .unwrap_or(Value::Null);
    let serving = !running_head.is_empty() && running_head == checkout_head;
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return json!({
            "ready": serving,
            "revision": Value::Null,
            "prewarm": prewarm,
        });
    };
    let Ok(manifest) = serde_json::from_str::<Value>(&text) else {
        return json!({
            "ready": serving,
            "revision": Value::Null,
            "prewarm": prewarm,
        });
    };
    let revision = manifest
        .get("sourceRevision")
        .and_then(Value::as_str)
        .unwrap_or("");
    let generation = manifest
        .get("generation")
        .and_then(Value::as_str)
        .unwrap_or("");
    json!({
        "ready": serving || (!checkout_head.is_empty() && revision == checkout_head),
        "revision": if revision.is_empty() { Value::Null } else { json!(revision) },
        "generation": if generation.is_empty() { Value::Null } else { json!(generation) },
        "prewarm": prewarm,
    })
}

fn build_check_payload(
    current: &str,
    state: &GitState,
    loaded: &SourceIdentity,
    current_identity: &SourceIdentity,
    update_repo: &str,
    latest: Result<LatestVersion, UpdateFailure>,
    relation: &UpstreamRelation,
    prepared: &Value,
) -> Value {
    let update_method = if state.is_git { "git" } else { "tarball" };
    let blocking: Vec<String> = state.blocking.iter().take(20).cloned().collect();
    let code_pending = code_pending_projection(loaded, current_identity);
    let needs_restart = code_pending
        .get("pending")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    match latest {
        Ok(latest) => {
            let (update_available, behind_count, can_apply) =
                update_availability(current, state, loaded, &latest, relation);
            json!({
                "current": current,
                "latest": latest.version,
                "tag": latest.tag,
                "update_available": update_available,
                "behind_count": behind_count,
                "can_apply": can_apply,
                "needs_restart": needs_restart,
                "can_fast_forward": relation.checkout_is_ancestor,
                "running_is_ancestor": relation.running_is_ancestor,
                "diverged": update_available && !relation.running_is_ancestor,
                "git_available": state.is_git,
                "update_method": update_method,
                "dirty": state.dirty,
                "blocking": blocking,
                "runtime_changes": state.runtime_changes,
                "generated_changes": state.generated_changes,
                "code_pending": code_pending,
                "repo": update_repo,
                "error": Value::Null,
                "error_kind": Value::Null,
                "error_detail": Value::Null,
                "current_commit": state.head,
                "checkout_commit": state.head,
                "running_commit": loaded.revision.as_deref().or(loaded.head.as_deref()),
                "latest_commit": latest.commit,
                "runtime_prepared": prepared,
                "branch": state.branch,
                "upstream": state.upstream,
            })
        }
        Err(error) => json!({
            "current": current,
            "latest": Value::Null,
            "tag": Value::Null,
            "update_available": false,
            "behind_count": 0,
            "can_apply": false,
            "needs_restart": needs_restart,
            "can_fast_forward": relation.checkout_is_ancestor,
            "running_is_ancestor": relation.running_is_ancestor,
            "diverged": false,
            "git_available": state.is_git,
            "update_method": update_method,
            "dirty": state.dirty,
            "blocking": blocking,
            "runtime_changes": state.runtime_changes,
            "generated_changes": state.generated_changes,
            "code_pending": code_pending,
            "repo": update_repo,
            "error": failure_message(error.kind),
            "error_kind": error.kind,
            "error_detail": error.detail,
            "current_commit": state.head,
            "checkout_commit": state.head,
            "running_commit": loaded.revision.as_deref().or(loaded.head.as_deref()),
            "latest_commit": Value::Null,
            "runtime_prepared": prepared,
            "branch": state.branch,
            "upstream": state.upstream,
        }),
    }
}

fn update_state_path(routes: &NativeRoutes) -> PathBuf {
    routes.data_dir().join("update_apply_state.json")
}

fn write_apply_state(path: &Path, state: Value) {
    let _ = update_json_file_atomic::<_, (), String>(path, json!({}), false, move |_| {
        Ok((Some(state), ()))
    });
}

/// Project the persisted apply state onto a fresh check payload so a page
/// reload can re-attach a running download or offer the restart after a
/// finished pull. The state file uses snake_case; the old camelCase field
/// names stay readable so an apply started by a previous build still projects.
fn enrich_with_apply_state(routes: &NativeRoutes, payload: &mut Value) {
    let path = update_state_path(routes);
    let Ok(text) =
        read_regular_nofollow_to_string_bounded(&path, crate::MAX_NATIVE_JSON_BODY_BYTES)
    else {
        return;
    };
    let Ok(state) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    match state.get("status").and_then(Value::as_str).unwrap_or("") {
        "running" => {
            let task_id = state
                .get("task_id")
                .or_else(|| state.get("taskId"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let live_task = update_running_lock()
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            if !task_id.is_empty() && live_task.as_deref() == Some(task_id) {
                payload["apply_in_progress"] = json!({
                    "task_id": task_id,
                    "started_at": state
                        .get("started_at")
                        .or_else(|| state.get("startedAt"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    "old_version": state.get("old_version").cloned().unwrap_or(Value::Null),
                });
            }
        }
        "done" => {
            let needs_restart = state
                .get("needs_restart")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let new_version = state
                .get("new_version")
                .and_then(Value::as_str)
                .unwrap_or("");
            let new_commit = state
                .get("new_commit")
                .or_else(|| state.get("newCommit"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let running_commit = payload
                .get("running_commit")
                .and_then(Value::as_str)
                .unwrap_or("");
            let current = payload.get("current").and_then(Value::as_str).unwrap_or("");
            let commit_moved = !new_commit.is_empty() && new_commit != running_commit;
            if needs_restart
                && (!new_version.is_empty() || commit_moved)
                && (new_version != current || commit_moved)
            {
                payload["pending_restart"] = json!({
                    "new_version": if new_version.is_empty() { current } else { new_version },
                    "old_version": state.get("old_version").cloned().unwrap_or(Value::Null),
                    "new_commit": if new_commit.is_empty() { Value::Null } else { json!(new_commit) },
                    "old_commit": state.get("old_commit").or_else(|| state.get("oldCommit")).cloned().unwrap_or(Value::Null),
                    "running_commit": if running_commit.is_empty() { Value::Null } else { json!(running_commit) },
                    "method": state.get("method").cloned().unwrap_or(Value::Null),
                    "finished_at": state.get("finished_at").cloned().unwrap_or(Value::Null),
                    "changed": true,
                    "deps_changed": state
                        .get("deps_changed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    "deps_installed": state
                        .get("deps_installed")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    "error": state.get("error").and_then(Value::as_str).unwrap_or(""),
                    "detail": state.get("detail").and_then(Value::as_str).unwrap_or(""),
                });
            }
        }
        _ => {}
    }
}

fn read_project_version(project_root: &Path) -> String {
    read_regular_nofollow_to_string_bounded(
        &project_root.join("VERSION"),
        crate::MAX_NATIVE_JSON_BODY_BYTES,
    )
    .ok()
    .map(|text| text.trim().to_owned())
    .filter(|text| !text.is_empty())
    .unwrap_or_else(|| "0.0.0".to_owned())
}

fn changed_paths(repo: &Path, old_commit: &str, new_commit: &str) -> Option<Vec<String>> {
    let range = format!("{old_commit}..{new_commit}");
    let output = run_git_with_timeout(
        repo,
        &["diff", "--name-only", "-z", &range],
        Duration::from_secs(GIT_TIMEOUT_SECS),
    )
    .filter(|output| output.status.success())?;
    Some(
        String::from_utf8_lossy(&output.stdout)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Restore only the generated tracked files that the incoming revision also
/// changes. A frontend build rewrites the published Vite graph, so a
/// fast-forward would otherwise refuse over reproducible output. Files the
/// incoming revision does not touch are left exactly as the running page
/// expects.
fn restore_generated_overlap(
    repo: &Path,
    old_commit: &str,
    new_commit: &str,
) -> Result<(), (String, String)> {
    let Some(paths) = changed_paths(repo, old_commit, new_commit) else {
        return Err((
            "Update failed".to_owned(),
            "could not read the incoming revision's changed paths".to_owned(),
        ));
    };
    let generated: Vec<String> = paths
        .into_iter()
        .filter(|path| classify_working_tree_path(path) == WorkingTreeClass::Generated)
        .collect();
    if generated.is_empty() {
        return Ok(());
    }
    let mut args: Vec<&str> = vec!["restore", "--source=HEAD", "--worktree", "--"];
    args.extend(generated.iter().map(String::as_str));
    let output = run_git_with_timeout(repo, &args, Duration::from_secs(GIT_TIMEOUT_SECS))
        .ok_or_else(|| {
            (
                "Update failed".to_owned(),
                "could not restore generated tracked output before fast-forward".to_owned(),
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(("Update failed".to_owned(), stderr));
    }
    Ok(())
}

/// Fetch the configured upstream and fast-forward the checkout to it without
/// network access in the merge step. Returns whether files changed, whether
/// the running process must restart, and the exact old/new commits.
fn apply_git_update(
    repo: &Path,
    running_revision: Option<&str>,
) -> Result<AppliedUpdate, (String, String)> {
    let old_commit = run_git(repo, &["rev-parse", "HEAD"]).ok_or_else(|| {
        (
            "Update failed".to_owned(),
            "the checkout has no readable HEAD".to_owned(),
        )
    })?;
    let (remote, branch) = resolve_update_upstream(repo);
    let latest = fetch_upstream_latest(repo, &remote, &branch)
        .map_err(|error| ("Update failed".to_owned(), error.detail))?;
    let upstream_commit = latest.commit.ok_or_else(|| {
        (
            "Update failed".to_owned(),
            "the fetched upstream has no commit".to_owned(),
        )
    })?;
    if old_commit != upstream_commit && !is_ancestor(repo, &old_commit, &upstream_commit) {
        return Err((
            "Update failed".to_owned(),
            format!(
                "the checkout cannot fast-forward to {upstream_commit}; local commits diverged"
            ),
        ));
    }
    let detail = if old_commit != upstream_commit {
        restore_generated_overlap(repo, &old_commit, &upstream_commit)?;
        let observed = inspect_git_state(repo);
        if observed.dirty {
            return Err((
                "Update failed".to_owned(),
                "working tree still has tracked source edits after preparing generated output"
                    .to_owned(),
            ));
        }
        let output = run_git_with_timeout(
            repo,
            &["merge", "--ff-only", &upstream_commit],
            Duration::from_secs(GIT_TIMEOUT_SECS),
        )
        .ok_or_else(|| {
            (
                "Update failed".to_owned(),
                "git merge --ff-only failed or timed out".to_owned(),
            )
        })?;
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if !output.status.success() {
            return Err((
                "Update failed".to_owned(),
                if stderr.is_empty() { stdout } else { stderr },
            ));
        }
        stdout
    } else {
        "Already at the fetched upstream commit".to_owned()
    };
    let new_commit = run_git(repo, &["rev-parse", "HEAD"]).ok_or_else(|| {
        (
            "Update failed".to_owned(),
            "the checkout has no readable HEAD after the fast-forward".to_owned(),
        )
    })?;
    let changed = new_commit != old_commit;
    let needs_restart = running_revision
        .filter(|revision| is_git_oid(revision))
        .map_or(changed, |running| running != new_commit);
    let new_version = read_project_version(repo);
    Ok(AppliedUpdate {
        changed,
        needs_restart,
        new_version,
        old_commit,
        new_commit,
        detail,
    })
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/update/check") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            let force = crate::routes::query_param(query, "force").is_some_and(|value| {
                matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
            });
            let project_root = routes.project_root();
            let version = routes.server_build().to_owned();
            let update_repo = update_repo();
            let repo_override = repo_override_set();
            let observed = {
                let repo = project_root.clone();
                crate::spawn_blocking(move || {
                    let state = inspect_git_state(&repo);
                    let current = observe_source_identity(&repo);
                    (state, current)
                })
                .await
                .unwrap_or_else(|_| (GitState::default(), SourceIdentity::default()))
            };
            let (state, current_identity) = observed;
            let loaded = boot_source_identity();
            if !state.is_git && update_release::is_signed_release_install(&project_root) {
                let channel_override = crate::routes::query_param(query, "channel")
                    .and_then(|raw| ReleaseChannel::parse(&raw));
                if let Ok(rel) = update_release::check_signed_release(
                    &project_root,
                    &version,
                    &update_repo,
                    channel_override,
                    force,
                )
                .await
                {
                    let prepared = prepared_runtime(&project_root, &state.head, "");
                    let mut map = Map::new();
                    map.insert("current".into(), json!(version));
                    map.insert("latest".into(), json!(rel.version));
                    map.insert("tag".into(), json!(rel.tag));
                    map.insert("update_available".into(), json!(rel.update_available));
                    map.insert("behind_count".into(), json!(0));
                    map.insert("can_apply".into(), json!(rel.can_apply));
                    map.insert("needs_restart".into(), json!(false));
                    map.insert("can_fast_forward".into(), json!(true));
                    map.insert("running_is_ancestor".into(), json!(true));
                    map.insert("diverged".into(), json!(false));
                    map.insert("git_available".into(), json!(false));
                    map.insert("update_method".into(), json!("tarball"));
                    map.insert("release_mode".into(), json!("signed_slot"));
                    map.insert("strategy".into(), json!(rel.strategy));
                    map.insert("requires_restart".into(), json!(rel.requires_restart));
                    map.insert("download_bytes".into(), json!(rel.download_bytes));
                    map.insert("artifact_file".into(), json!(rel.artifact_file));
                    map.insert("compression".into(), json!(rel.compression));
                    map.insert("signature_verified".into(), json!(rel.signature_verified));
                    map.insert("verified_key_id".into(), json!(rel.verified_key_id));
                    map.insert("manifest_url".into(), json!(rel.manifest_url));
                    map.insert("channel".into(), json!(rel.channel));
                    map.insert("platform".into(), json!(rel.platform));
                    map.insert("rollout_percent".into(), json!(rel.rollout_percent));
                    map.insert("staged_version".into(), json!(rel.staged_version));
                    map.insert("previous_version".into(), json!(rel.previous_version));
                    map.insert("rollback_available".into(), json!(rel.rollback_available));
                    map.insert("last_rollback".into(), rel.last_rollback);
                    map.insert("dirty".into(), json!(false));
                    map.insert("blocking".into(), json!([]));
                    map.insert("runtime_changes".into(), json!(0));
                    map.insert("generated_changes".into(), json!(0));
                    map.insert(
                        "code_pending".into(),
                        code_pending_projection(&loaded, &current_identity),
                    );
                    map.insert("repo".into(), json!(update_repo));
                    map.insert("error".into(), Value::Null);
                    map.insert("error_kind".into(), Value::Null);
                    map.insert("error_detail".into(), Value::Null);
                    map.insert("current_commit".into(), json!(""));
                    map.insert("checkout_commit".into(), json!(""));
                    map.insert("running_commit".into(), Value::Null);
                    map.insert("latest_commit".into(), Value::Null);
                    map.insert("runtime_prepared".into(), prepared);
                    map.insert("branch".into(), json!(""));
                    map.insert("upstream".into(), json!(""));
                    let mut payload = Value::Object(map);
                    enrich_with_apply_state(routes, &mut payload);
                    return Some(v4_conditional_read_response(
                        method, headers, &payload, request_id,
                    ));
                }
            }
            let latest =
                cached_latest_version(&project_root, &state, &update_repo, repo_override, force)
                    .await;
            let relation = match latest.as_ref().ok().and_then(|item| item.commit.clone()) {
                Some(upstream_commit) => {
                    let repo = project_root.clone();
                    let running = loaded.revision.clone().or_else(|| loaded.head.clone());
                    let checkout = state.head.clone();
                    crate::spawn_blocking(move || {
                        observe_upstream_relation(
                            &repo,
                            running.as_deref(),
                            &checkout,
                            &upstream_commit,
                        )
                    })
                    .await
                    .unwrap_or_default()
                }
                None => UpstreamRelation::default(),
            };
            let running_head = loaded
                .revision
                .as_deref()
                .or(loaded.head.as_deref())
                .unwrap_or("");
            let prepared = prepared_runtime(&project_root, &state.head, running_head);
            let mut payload = build_check_payload(
                &version,
                &state,
                &loaded,
                &current_identity,
                &update_repo,
                latest,
                &relation,
                &prepared,
            );
            enrich_with_apply_state(routes, &mut payload);
            Some(v4_conditional_read_response(
                method, headers, &payload, request_id,
            ))
        }
        (&Method::POST, "/api/v4/update/apply") => {
            let Some(ctx) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            if !ctx.has_scope("admin") {
                return Some(v4_forbidden(
                    method,
                    "Insufficient scope: 'admin' required",
                    path,
                    request_id,
                ));
            }
            let obj = if body.is_empty() {
                Map::new()
            } else {
                match parse_json_body(body, headers, true, false, None) {
                    Ok(map) => map,
                    Err(message) => {
                        return Some(v4_bad_request(method, &message, path, request_id));
                    }
                }
            };
            let dry_run = obj.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
            let action = obj
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("apply")
                .to_owned();
            let stage_only = obj
                .get("stage_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let force_rollout = obj.get("force").and_then(Value::as_bool).unwrap_or(false);
            let channel_override = obj
                .get("channel")
                .and_then(Value::as_str)
                .and_then(ReleaseChannel::parse);

            {
                let guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(active_id) = guard.as_ref() {
                    return Some(v4_conflict(
                        method,
                        &format!("An update is already running (task {active_id})"),
                        path,
                        request_id,
                    ));
                }
            }

            let project_root = routes.project_root();
            let check_state = {
                let repo = project_root.clone();
                crate::spawn_blocking(move || inspect_git_state(&repo))
                    .await
                    .unwrap_or_else(|_| GitState::default())
            };
            let use_signed_release = action == "rollback"
                || (!check_state.is_git
                    && update_release::is_signed_release_install(&project_root));
            if !check_state.is_git && !use_signed_release {
                return Some(v4_bad_request(
                    method,
                    "Self-update requires a git checkout or packaged release installation",
                    path,
                    request_id,
                ));
            }
            if check_state.is_git && !use_signed_release && check_state.dirty {
                return Some(v4_conflict(
                    method,
                    "Working tree has uncommitted tracked changes; commit or stash before updating",
                    path,
                    request_id,
                ));
            }

            let task_id = format!(
                "upd_{}",
                random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
            );
            {
                let mut guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *guard = Some(task_id.clone());
            }

            let old_version = routes.server_build().to_owned();
            let started_at = now_seconds();
            let state_path = update_state_path(routes);
            let method_label = if use_signed_release { "release" } else { "git" };
            let running_state = json!({
                "task_id": task_id.clone(),
                "status": "running",
                "started_at": started_at,
                "old_version": old_version.clone(),
                "method": method_label,
                "dry_run": dry_run,
            });
            {
                let path = state_path.clone();
                let state = running_state;
                let _ = crate::spawn_blocking(move || write_apply_state(&path, state)).await;
            }

            let repo_bg = project_root;
            let state_path_bg = state_path;
            let task_id_bg = task_id.clone();
            let old_version_bg = old_version;
            let running_bg = boot_source_identity().revision;
            let push_hub_bg = routes.push_hub().cloned();
            let update_repo_bg = update_repo();
            let owner_str = owner_id.to_string();
            crate::spawn_task(async move {
                let old_version_for_pull = old_version_bg.clone();
                let running_for_apply = running_bg.clone();
                let (
                    status_str,
                    changed,
                    needs_restart,
                    hot_reloaded,
                    staged_only_out,
                    new_version,
                    old_commit,
                    new_commit,
                    strategy,
                    verified_key_id,
                    storage_backup,
                    detail,
                    error_text,
                ) = if use_signed_release {
                    let release_res = if dry_run {
                        Ok(update_release::AppliedReleaseOutcome {
                            changed: false,
                            needs_restart: false,
                            hot_reloaded: false,
                            staged_only: stage_only,
                            new_version: old_version_for_pull,
                            strategy: "dry_run".to_owned(),
                            detail: "Dry-run release update check complete".to_owned(),
                            verified_key_id: None,
                            storage_backup: None,
                        })
                    } else if action == "rollback" {
                        let root_for_rb = repo_bg.clone();
                        crate::spawn_blocking(move || {
                            update_release::rollback_signed_release(&root_for_rb)
                        })
                        .await
                        .unwrap_or_else(|err| Err(("Rollback failed".to_owned(), err.to_string())))
                    } else {
                        update_release::apply_signed_release(
                            &repo_bg,
                            &old_version_for_pull,
                            &update_repo_bg,
                            channel_override,
                            force_rollout,
                            stage_only,
                            push_hub_bg.as_ref(),
                            &task_id_bg,
                            &owner_str,
                        )
                        .await
                    };
                    match release_res {
                        Ok(outcome) => (
                            "done",
                            outcome.changed,
                            outcome.needs_restart,
                            outcome.hot_reloaded,
                            outcome.staged_only,
                            outcome.new_version,
                            String::new(),
                            String::new(),
                            outcome.strategy,
                            outcome.verified_key_id,
                            outcome.storage_backup,
                            outcome.detail,
                            String::new(),
                        ),
                        Err((error, detail)) => (
                            "error",
                            false,
                            false,
                            false,
                            false,
                            old_version_bg.clone(),
                            String::new(),
                            String::new(),
                            "failed".to_owned(),
                            None,
                            None,
                            detail,
                            error,
                        ),
                    }
                } else {
                    let result = crate::spawn_blocking(move || {
                        if dry_run {
                            return Ok::<AppliedUpdate, (String, String)>(AppliedUpdate {
                                changed: false,
                                needs_restart: false,
                                new_version: old_version_for_pull,
                                old_commit: String::new(),
                                new_commit: String::new(),
                                detail: "Dry-run update check complete".to_owned(),
                            });
                        }
                        apply_git_update(&repo_bg, running_for_apply.as_deref())
                    })
                    .await
                    .unwrap_or_else(|error| Err(("Update failed".to_owned(), error.to_string())));

                    match result {
                        Ok(applied) => (
                            "done",
                            applied.changed,
                            applied.needs_restart,
                            false,
                            false,
                            applied.new_version,
                            applied.old_commit,
                            applied.new_commit,
                            "git".to_owned(),
                            None,
                            None,
                            applied.detail,
                            String::new(),
                        ),
                        Err((error, detail)) => (
                            "error",
                            false,
                            false,
                            false,
                            false,
                            old_version_bg.clone(),
                            String::new(),
                            String::new(),
                            "git".to_owned(),
                            None,
                            None,
                            detail,
                            error,
                        ),
                    }
                };

                let finished_at = now_seconds();
                let terminal_state = json!({
                    "task_id": task_id_bg.clone(),
                    "status": status_str,
                    "started_at": started_at,
                    "finished_at": finished_at,
                    "old_version": old_version_bg.clone(),
                    "new_version": new_version.clone(),
                    "needs_restart": needs_restart,
                    "hot_reloaded": hot_reloaded,
                    "staged_only": staged_only_out,
                    "method": method_label,
                    "strategy": strategy.clone(),
                    "verified_key_id": verified_key_id.clone(),
                    "storage_backup": storage_backup.clone(),
                    "changed": changed,
                    "old_commit": old_commit.clone(),
                    "new_commit": new_commit.clone(),
                    "running_commit": running_bg.clone(),
                    "deps_changed": false,
                    "deps_installed": false,
                    "error": error_text.clone(),
                    "detail": detail.clone(),
                });
                {
                    let path = state_path_bg.clone();
                    let state = terminal_state;
                    let _ = crate::spawn_blocking(move || write_apply_state(&path, state)).await;
                }

                if let Some(hub) = push_hub_bg {
                    let frame = json!({
                        "channel": "update",
                        "taskId": task_id_bg.clone(),
                        "type": "done",
                        "ok": status_str == "done",
                        "changed": changed,
                        "needs_restart": needs_restart,
                        "hot_reloaded": hot_reloaded,
                        "staged_only": staged_only_out,
                        "strategy": strategy,
                        "verified_key_id": verified_key_id,
                        "storage_backup": storage_backup,
                        "new_version": new_version,
                        "old_version": old_version_bg,
                        "old_commit": old_commit,
                        "new_commit": new_commit,
                        "running_commit": running_bg,
                        "deps_changed": false,
                        "deps_installed": false,
                        "error": error_text,
                        "detail": detail,
                    });
                    if let Ok(text) = serde_json::to_string(&frame) {
                        hub.deliver("update", &task_id_bg, &owner_str, None, Arc::from(text));
                    }
                }

                let mut guard = update_running_lock()
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                *guard = None;
                if let Ok(mut cache) = update_check_cache().lock() {
                    *cache = None;
                }
            });

            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "taskId": task_id,
                    "started": true,
                    "dryRun": dry_run,
                    "method": method_label,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The boot capture must never block its caller (composition binds the
    /// listener right after asking for it), and a read issued while the
    /// capture is still pending must not latch over the captured identity.
    /// BOOT_SOURCE is process-global, so this test is the capture's only
    /// driver in this test binary.
    #[test]
    fn source_identity_capture_runs_off_the_callers_path() {
        use std::sync::mpsc;

        let (started_tx, started_rx) = mpsc::channel::<()>();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        spawn_source_identity_capture(PathBuf::from("."), move |_| {
            let _ = started_tx.send(());
            let _ = release_rx.recv();
            SourceIdentity {
                revision: Some("aaaaaaaaaaaa".to_owned()),
                head: Some("aaaaaaaaaaaa".to_owned()),
                dirty: Some(false),
                digest: Some("digest-boot".to_owned()),
            }
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("capture thread started without blocking the caller");

        let pending = boot_source_identity();
        assert_eq!(pending.head, None);
        assert_eq!(pending.digest, None);

        let _ = release_tx.send(());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if boot_source_identity().digest.as_deref() == Some("digest-boot") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "captured identity never became visible"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let captured = boot_source_identity();
        assert_eq!(captured.head.as_deref(), Some("aaaaaaaaaaaa"));
        assert_eq!(captured.dirty, Some(false));
    }

    #[test]
    fn latest_release_prefers_highest_semver_and_skips_non_semver_tags() {
        let payload = json!({
            "tags": [
                {"name": "nightly"},
                {"name": "v0.9.9"},
                {"name": "v0.10.1"},
                {"name": "v0.10.0"},
            ],
        });
        let latest = select_latest_release(200, &payload, "rangehow/ToFu").unwrap();
        assert_eq!(latest.tag, "v0.10.1");
        assert_eq!(latest.version, "0.10.1");

        // GitHub's /repos/{owner}/{repo}/tags returns a top-level JSON array.
        let array_payload = json!([
            {"name": "nightly"},
            {"name": "v0.19.3"},
            {"name": "v0.19.4"},
        ]);
        let latest_arr = select_latest_release(200, &array_payload, "rangehow/ToFu").unwrap();
        assert_eq!(latest_arr.tag, "v0.19.4");
        assert_eq!(latest_arr.version, "0.19.4");
    }

    #[test]
    fn latest_release_reports_rate_limit_and_missing_tags() {
        let limited = select_latest_release(403, &Value::Null, "rangehow/ToFu").unwrap_err();
        assert_eq!(limited.kind, "rate_limited");
        assert!(limited.detail.contains("HTTP 403"));

        let empty = select_latest_release(200, &json!({"tags": []}), "rangehow/ToFu").unwrap_err();
        assert_eq!(empty.kind, "no_tags");
        assert_eq!(empty.detail, "rangehow/ToFu");
    }

    #[test]
    fn official_github_url_matches_canonical_forms() {
        for url in [
            "https://github.com/rangehow/ToFu.git",
            "http://github.com/rangehow/ToFu/",
            "https://user:token@github.com/rangehow/ToFu.git",
            "ssh://git@github.com:22/rangehow/ToFu.git",
            "git@github.com:rangehow/ToFu.git",
            "https://github.com/RANGEHOW/TOFU.git",
        ] {
            assert!(is_official_github_url(url, "rangehow/ToFu"), "{url}");
        }
        for url in [
            "ssh://git@git.example.test/~team/tofu.git",
            "https://github.com/rangehow/ToFu-fork.git",
            "https://github.com/rangehow/ToFu/extra.git",
            "/srv/mirrors/github.com/rangehow/ToFu.git",
        ] {
            assert!(!is_official_github_url(url, "rangehow/ToFu"), "{url}");
        }
    }

    #[test]
    fn working_tree_status_separates_source_runtime_and_generated_churn() {
        let status = " M .tofu/skills/mine.md\n M data/app.db\n M static/vite/manifest.json\nR  old.rs -> \"lib/new.rs\"\n?? lib/new.rs\n M server.py\n";
        let parsed = parse_working_tree_status(status);
        assert_eq!(parsed.runtime_changes, 2);
        assert_eq!(parsed.generated_changes, 1);
        assert_eq!(parsed.blocking, vec!["lib/new.rs", "server.py"]);
    }

    #[test]
    fn code_pending_prefers_the_loaded_committed_revision() {
        let loaded = SourceIdentity {
            revision: Some("aaaaaaaaaaaa".to_owned()),
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(false),
            digest: Some("digest-a".to_owned()),
        };
        let same = SourceIdentity {
            revision: loaded.revision.clone(),
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(true),
            digest: Some("digest-b".to_owned()),
        };
        let moved = SourceIdentity {
            revision: loaded.revision.clone(),
            head: Some("bbbbbbbbbbbb".to_owned()),
            dirty: Some(false),
            digest: Some("digest-c".to_owned()),
        };
        assert_eq!(code_pending_projection(&loaded, &same)["pending"], false);
        assert_eq!(code_pending_projection(&loaded, &moved)["pending"], true);
        assert_eq!(
            code_pending_projection(&loaded, &moved)["current_head"],
            "bbbbbbbbbbbb"
        );

        // A manually built binary has no embedded revision: the boot-frozen
        // source digest decides.
        let manual = SourceIdentity {
            revision: None,
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(false),
            digest: Some("digest-a".to_owned()),
        };
        let edited = SourceIdentity {
            revision: None,
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(true),
            digest: Some("digest-b".to_owned()),
        };
        assert_eq!(code_pending_projection(&manual, &edited)["pending"], true);
        assert_eq!(
            code_pending_projection(&SourceIdentity::default(), &edited)["pending"],
            Value::Null
        );
    }

    #[test]
    fn update_availability_uses_commits_not_only_the_version() {
        let state = GitState {
            is_git: true,
            head: "aaaaaaaaaaaa".to_owned(),
            dirty: false,
            ..GitState::default()
        };
        let loaded = SourceIdentity {
            revision: Some("aaaaaaaaaaaa".to_owned()),
            head: Some("aaaaaaaaaaaa".to_owned()),
            ..SourceIdentity::default()
        };
        let latest = LatestVersion {
            tag: "bbbbbbbbbbbb".to_owned(),
            version: "0.19.4".to_owned(),
            commit: Some("bbbbbbbbbbbb".to_owned()),
        };
        let relation = UpstreamRelation {
            behind: 2,
            running_is_ancestor: true,
            checkout_is_ancestor: true,
        };
        let (available, behind, can_apply) =
            update_availability("0.19.4", &state, &loaded, &latest, &relation);
        assert!(available, "same VERSION must not hide new commits");
        assert_eq!(behind, 2);
        assert!(can_apply);

        let mut dirty = state.clone();
        dirty.dirty = true;
        let (_, _, can_apply) = update_availability("0.19.4", &dirty, &loaded, &latest, &relation);
        assert!(!can_apply, "source edits still block apply");

        let mut checkout_already_there = state.clone();
        checkout_already_there.head = "bbbbbbbbbbbb".to_owned();
        let (available, _, can_apply) = update_availability(
            "0.19.4",
            &checkout_already_there,
            &loaded,
            &latest,
            &relation,
        );
        assert!(available);
        assert!(!can_apply, "nothing to pull; only a restart is needed");

        let diverged = UpstreamRelation {
            behind: 2,
            running_is_ancestor: false,
            checkout_is_ancestor: false,
        };
        let (available, _, can_apply) =
            update_availability("0.19.4", &state, &loaded, &latest, &diverged);
        assert!(available);
        assert!(
            !can_apply,
            "fast-forward is impossible when local commits diverged"
        );

        let same_commit = LatestVersion {
            commit: Some("aaaaaaaaaaaa".to_owned()),
            ..latest
        };
        let (available, behind, can_apply) =
            update_availability("0.19.4", &state, &loaded, &same_commit, &relation);
        assert!(!available);
        assert_eq!(
            behind, 2,
            "behind is the observation, availability is the verdict"
        );
        assert!(!can_apply);
    }

    #[test]
    fn check_payload_matches_the_frontend_contract() {
        let state = GitState {
            is_git: true,
            head: "aaaaaaaaaaaa".to_owned(),
            branch: "main".to_owned(),
            upstream_remote: "origin".to_owned(),
            upstream_branch: "main".to_owned(),
            upstream: "origin/main".to_owned(),
            remote_url: "https://github.com/rangehow/ToFu.git".to_owned(),
            dirty: true,
            blocking: vec!["server.py".to_owned()],
            runtime_changes: 2,
            generated_changes: 3,
        };
        let loaded = SourceIdentity {
            revision: Some("aaaaaaaaaaaa".to_owned()),
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(true),
            digest: Some("loaded".to_owned()),
        };
        let current = SourceIdentity {
            revision: None,
            head: Some("aaaaaaaaaaaa".to_owned()),
            dirty: Some(true),
            digest: Some("current".to_owned()),
        };
        let payload = build_check_payload(
            "0.19.4",
            &state,
            &loaded,
            &current,
            "rangehow/ToFu",
            Ok(LatestVersion {
                tag: "bbbbbbbbbbbb".to_owned(),
                version: "0.20.0".to_owned(),
                commit: Some("bbbbbbbbbbbb".to_owned()),
            }),
            &UpstreamRelation {
                behind: 2,
                running_is_ancestor: true,
                checkout_is_ancestor: true,
            },
            &json!({"ready": true, "revision": "aaaaaaaaaaaa"}),
        );
        assert_eq!(payload["current"], "0.19.4");
        assert_eq!(payload["latest"], "0.20.0");
        assert_eq!(payload["update_available"], true);
        assert_eq!(payload["behind_count"], 2);
        assert_eq!(payload["can_apply"], false);
        assert_eq!(payload["update_method"], "git");
        assert_eq!(payload["dirty"], true);
        assert_eq!(payload["blocking"], json!(["server.py"]));
        assert_eq!(payload["generated_changes"], 3);
        assert_eq!(payload["code_pending"]["pending"], false);
        assert_eq!(payload["running_commit"], "aaaaaaaaaaaa");
        assert_eq!(payload["latest_commit"], "bbbbbbbbbbbb");
        assert_eq!(payload["runtime_prepared"]["ready"], true);
        assert!(payload["error"].is_null());
        assert!(payload["error_kind"].is_null());
    }

    #[test]
    fn check_payload_keeps_current_version_on_source_failure() {
        let state = GitState::default();
        let payload = build_check_payload(
            "0.19.4",
            &state,
            &SourceIdentity::default(),
            &SourceIdentity::default(),
            "rangehow/ToFu",
            Err(UpdateFailure {
                kind: "rate_limited",
                detail: "HTTP 403".to_owned(),
            }),
            &UpstreamRelation::default(),
            &json!({"ready": false, "revision": Value::Null}),
        );
        assert_eq!(payload["current"], "0.19.4");
        assert!(payload["latest"].is_null());
        assert_eq!(payload["update_available"], false);
        assert_eq!(payload["update_method"], "tarball");
        assert_eq!(payload["error_kind"], "rate_limited");
        assert!(payload["error"].as_str().unwrap().contains("rate-limited"));
    }

    fn git(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Tofu Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Tofu Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn local_upstream_observation_never_needs_the_network() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("VERSION"), "0.19.4\n").unwrap();
        git(repo, &["add", "VERSION"]);
        git(repo, &["commit", "-q", "-m", "base"]);
        git(repo, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let latest = local_upstream_latest(repo, "origin", "main").unwrap();
        assert_eq!(latest.version, "0.19.4");
        let head = git(repo, &["rev-parse", "HEAD"]);
        assert_eq!(latest.commit.as_deref(), Some(head.as_str()));
    }

    #[test]
    fn prepared_runtime_requires_the_exact_checkout_revision() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let generation_dir = root.join("target/tofu-managed-server");
        std::fs::create_dir_all(&generation_dir).unwrap();
        std::fs::write(
            generation_dir.join("generation.json"),
            r#"{"sourceRevision":"aaaaaaaaaaaa","generation":"gen-a"}"#,
        )
        .unwrap();
        let ready = prepared_runtime(root, "aaaaaaaaaaaa", "000000000000");
        assert_eq!(ready["ready"], true);
        assert_eq!(ready["generation"], "gen-a");
        let stale = prepared_runtime(root, "bbbbbbbbbbbb", "000000000000");
        assert_eq!(stale["ready"], false);
        assert_eq!(stale["revision"], "aaaaaaaaaaaa");
        let serving = prepared_runtime(root, "bbbbbbbbbbbb", "bbbbbbbbbbbb");
        assert_eq!(
            serving["ready"], true,
            "the serving revision needs no restart"
        );
    }

    #[test]
    fn generated_overlap_is_restored_and_the_fast_forward_succeeds() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.join("static/vite")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/lib.rs"), "pub fn old() {}\n").unwrap();
        std::fs::write(repo.join("static/vite/manifest.json"), "{\"old\":true}\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "base"]);
        let old_commit = git(repo, &["rev-parse", "HEAD"]);

        git(repo, &["checkout", "-q", "-b", "upstream"]);
        std::fs::write(repo.join("src/lib.rs"), "pub fn new() {}\n").unwrap();
        std::fs::write(repo.join("static/vite/manifest.json"), "{\"new\":true}\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "upstream"]);
        let upstream_commit = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-q", "main"]);

        // A frontend build rewrote the published graph after the base commit.
        std::fs::write(
            repo.join("static/vite/manifest.json"),
            "{\"generated\":true}\n",
        )
        .unwrap();
        assert!(
            !inspect_git_state(repo).dirty,
            "generated output is tolerated"
        );
        restore_generated_overlap(repo, &old_commit, &upstream_commit).unwrap();
        assert_eq!(
            git(
                repo,
                &["diff", "--quiet", "HEAD", "--", "static/vite/manifest.json"]
            ),
            ""
        );
        git(repo, &["merge", "-q", "--ff-only", &upstream_commit]);
        assert_eq!(
            std::fs::read_to_string(repo.join("src/lib.rs")).unwrap(),
            "pub fn new() {}\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("static/vite/manifest.json")).unwrap(),
            "{\"new\":true}\n"
        );
    }

    #[test]
    fn restore_generated_overlap_leaves_unrelated_build_output_alone() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::create_dir_all(repo.join("static/vite")).unwrap();
        std::fs::write(repo.join("static/vite/manifest.json"), "{\"base\":true}\n").unwrap();
        std::fs::write(repo.join("static/vite/untouched.json"), "{\"base\":true}\n").unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "base"]);
        let old_commit = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-q", "-b", "upstream"]);
        std::fs::write(
            repo.join("static/vite/manifest.json"),
            "{\"upstream\":true}\n",
        )
        .unwrap();
        git(repo, &["add", "."]);
        git(repo, &["commit", "-q", "-m", "upstream"]);
        let upstream_commit = git(repo, &["rev-parse", "HEAD"]);
        git(repo, &["checkout", "-q", "main"]);
        std::fs::write(
            repo.join("static/vite/manifest.json"),
            "{\"generated\":true}\n",
        )
        .unwrap();
        std::fs::write(
            repo.join("static/vite/untouched.json"),
            "{\"generated\":true}\n",
        )
        .unwrap();
        restore_generated_overlap(repo, &old_commit, &upstream_commit).unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.join("static/vite/manifest.json")).unwrap(),
            "{\"base\":true}\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("static/vite/untouched.json")).unwrap(),
            "{\"generated\":true}\n",
            "paths the incoming revision does not change keep the live build"
        );
    }

    #[test]
    fn run_git_with_timeout_drains_output_larger_than_pipe_buffer() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("large.txt"), "base\n").unwrap();
        git(repo, &["add", "large.txt"]);
        git(repo, &["commit", "-q", "-m", "base"]);
        // Exceed Linux's 64 KiB pipe buffer by 4× so a parent that waits for
        // exit before reading stdout deadlocks until timeout.
        let large_body = "x".repeat(256 * 1024) + "\n";
        std::fs::write(repo.join("large.txt"), &large_body).unwrap();
        let diff = run_git_with_timeout(repo, &["diff", "HEAD"], Duration::from_secs(5))
            .expect("large git diff must drain concurrently without deadlocking");
        assert!(diff.status.success());
        assert!(diff.stdout.len() > 256 * 1024);
        let identity = observe_source_identity(repo);
        assert_eq!(identity.dirty, Some(true));
        assert!(identity.digest.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn run_git_with_timeout_caps_output_at_max_body_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        git(repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("huge.txt"), "base\n").unwrap();
        git(repo, &["add", "huge.txt"]);
        git(repo, &["commit", "-q", "-m", "base"]);
        let huge_body = "x".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 128 * 1024) + "\n";
        std::fs::write(repo.join("huge.txt"), &huge_body).unwrap();
        let diff = run_git_with_timeout(repo, &["diff", "HEAD"], Duration::from_secs(10))
            .expect("oversized git diff must drain without deadlocking");
        assert!(diff.status.success());
        assert!(
            diff.stdout.len() <= crate::MAX_NATIVE_JSON_BODY_BYTES,
            "expected stdout <= {}, got {}",
            crate::MAX_NATIVE_JSON_BODY_BYTES,
            diff.stdout.len()
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_command_bounded_kills_hanging_child_and_caps_chatty_streams() {
        let temp = tempfile::tempdir().unwrap();
        let pid_file = temp.path().join("hang.pid");
        let pid_file_for_thread = pid_file.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let mut cmd = Command::new("/bin/sh");
            cmd.args([
                "-c",
                r#"echo $$ > "$1"; exec sleep 30"#,
                "_",
                pid_file_for_thread.to_str().unwrap(),
            ]);
            let _ = tx.send(run_command_bounded_with_cap(
                &mut cmd,
                Duration::from_millis(150),
                1024,
                "test_hang",
            ));
        });
        let outcome = rx.recv_timeout(Duration::from_secs(2));
        let pid = std::fs::read_to_string(&pid_file)
            .ok()
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty());
        if outcome.is_err() {
            if let Some(ref pid) = pid {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
            let _ = handle.join();
            panic!("run_command_bounded_with_cap did not time out hanging child promptly");
        }
        let _ = handle.join();
        assert!(
            outcome.unwrap().is_none(),
            "hanging child must time out and return None"
        );
        if let Some(ref pid) = pid {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            assert!(!alive, "hanging child pid {pid} survived timeout");
        }

        let cap = 1024;
        let mut chatty = Command::new("/bin/sh");
        chatty.args([
            "-c",
            "dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'a'; dd if=/dev/zero bs=4096 count=32 2>/dev/null | tr '\\0' 'b' >&2",
        ]);
        let out =
            run_command_bounded_with_cap(&mut chatty, Duration::from_secs(5), cap, "test_chatty")
                .expect("chatty child must drain both pipes without deadlocking");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), cap);
        assert_eq!(out.stderr.len(), cap);
        assert!(out.stdout.iter().all(|&b| b == b'a'));
        assert!(out.stderr.iter().all(|&b| b == b'b'));
    }

    struct UpdateStubStore;
    impl crate::routes::ApiStoragePort for UpdateStubStore {
        fn query(
            &self,
            _: &str,
            _: &Map<String, Value>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _: &str,
            _: &Map<String, Value>,
            _: Option<&str>,
        ) -> Result<Value, crate::routes::RouteStorageError> {
            Ok(json!({}))
        }
    }

    fn oversized_json(prefix: &str, suffix: &str) -> String {
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        format!("{prefix}{pad}{suffix}")
    }

    #[test]
    fn update_metadata_readers_reject_symlink_and_oversized_and_preserve_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        assert_eq!(read_project_version(root), "0.0.0");

        let real_dir = root.join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let real_ver = real_dir.join("VERSION");
        std::fs::write(&real_ver, "1.2.3\n").unwrap();
        let real_mgr = real_dir.join("server-manager-state.json");
        std::fs::write(&real_mgr, r#"{"prewarm":{"state":"warm"}}"#).unwrap();
        let real_gen = real_dir.join("generation.json");
        std::fs::write(
            &real_gen,
            r#"{"sourceRevision":"aaaaaaaaaaaa","generation":"gen-1"}"#,
        )
        .unwrap();
        let real_apply = real_dir.join("update_apply_state.json");
        std::fs::write(
            &real_apply,
            r#"{"status":"done","needs_restart":true,"new_version":"2.0.0"}"#,
        )
        .unwrap();

        // Normal reads succeed.
        let normal = root.join("normal");
        std::fs::create_dir_all(normal.join("data")).unwrap();
        std::fs::create_dir_all(normal.join("target/tofu-managed-server")).unwrap();
        std::fs::copy(&real_ver, normal.join("VERSION")).unwrap();
        std::fs::copy(&real_mgr, normal.join("data/server-manager-state.json")).unwrap();
        std::fs::copy(
            &real_gen,
            normal.join("target/tofu-managed-server/generation.json"),
        )
        .unwrap();
        std::fs::copy(&real_apply, normal.join("data/update_apply_state.json")).unwrap();
        assert_eq!(read_project_version(&normal), "1.2.3");
        let prep = prepared_runtime(&normal, "aaaaaaaaaaaa", "000000000000");
        assert_eq!(prep["ready"], true);
        assert_eq!(prep["prewarm"]["state"], "warm");
        let routes =
            NativeRoutes::with_store(Arc::new(UpdateStubStore)).with_data_dir(normal.join("data"));
        let mut payload = json!({"current": "1.2.3"});
        enrich_with_apply_state(&routes, &mut payload);
        assert_eq!(payload["pending_restart"]["new_version"], "2.0.0");

        // Oversized files fall back to defaults.
        let big = root.join("big");
        std::fs::create_dir_all(big.join("data")).unwrap();
        std::fs::create_dir_all(big.join("target/tofu-managed-server")).unwrap();
        std::fs::write(
            big.join("VERSION"),
            format!("1.2.3{}", " ".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1)),
        )
        .unwrap();
        std::fs::write(
            big.join("data/server-manager-state.json"),
            oversized_json(r#"{"prewarm":{"state":"warm"},"pad":""#, r#""}"#),
        )
        .unwrap();
        std::fs::write(
            big.join("target/tofu-managed-server/generation.json"),
            oversized_json(
                r#"{"sourceRevision":"aaaaaaaaaaaa","generation":"gen-1","pad":""#,
                r#""}"#,
            ),
        )
        .unwrap();
        std::fs::write(
            big.join("data/update_apply_state.json"),
            oversized_json(
                r#"{"status":"done","needs_restart":true,"new_version":"2.0.0","pad":""#,
                r#""}"#,
            ),
        )
        .unwrap();
        assert_eq!(read_project_version(&big), "0.0.0");
        let big_prep = prepared_runtime(&big, "aaaaaaaaaaaa", "000000000000");
        assert_eq!(big_prep["ready"], false);
        assert!(big_prep["revision"].is_null());
        assert!(big_prep["prewarm"].is_null());
        let big_routes =
            NativeRoutes::with_store(Arc::new(UpdateStubStore)).with_data_dir(big.join("data"));
        let mut big_payload = json!({"current": "1.2.3"});
        enrich_with_apply_state(&big_routes, &mut big_payload);
        assert!(big_payload.get("pending_restart").is_none());

        #[cfg(unix)]
        {
            let link = root.join("link");
            std::fs::create_dir_all(link.join("data")).unwrap();
            std::fs::create_dir_all(link.join("target/tofu-managed-server")).unwrap();
            std::os::unix::fs::symlink(&real_ver, link.join("VERSION")).unwrap();
            std::os::unix::fs::symlink(&real_mgr, link.join("data/server-manager-state.json"))
                .unwrap();
            std::os::unix::fs::symlink(
                &real_gen,
                link.join("target/tofu-managed-server/generation.json"),
            )
            .unwrap();
            std::os::unix::fs::symlink(&real_apply, link.join("data/update_apply_state.json"))
                .unwrap();
            assert_eq!(read_project_version(&link), "0.0.0");
            let link_prep = prepared_runtime(&link, "aaaaaaaaaaaa", "000000000000");
            assert_eq!(link_prep["ready"], false);
            assert!(link_prep["revision"].is_null());
            assert!(link_prep["prewarm"].is_null());
            let link_routes = NativeRoutes::with_store(Arc::new(UpdateStubStore))
                .with_data_dir(link.join("data"));
            let mut link_payload = json!({"current": "1.2.3"});
            enrich_with_apply_state(&link_routes, &mut link_payload);
            assert!(link_payload.get("pending_restart").is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn update_metadata_readers_reject_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};

        let tmp = tempfile::tempdir().unwrap();
        let cases: [(&str, &str); 4] = [
            ("version", "VERSION"),
            ("mgr", "data/server-manager-state.json"),
            ("gen", "target/tofu-managed-server/generation.json"),
            ("apply", "data/update_apply_state.json"),
        ];
        for (kind, rel) in cases {
            let root = tmp.path().join(kind);
            std::fs::create_dir_all(root.join("data")).unwrap();
            std::fs::create_dir_all(root.join("target/tofu-managed-server")).unwrap();
            let fifo = root.join(rel);
            let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
            assert!(status.success(), "mkfifo failed for {kind}");
            let root_bg = root.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let ok = match kind {
                    "version" => read_project_version(&root_bg) == "0.0.0",
                    "mgr" => prepared_runtime(&root_bg, "aaa", "bbb")["prewarm"].is_null(),
                    "gen" => prepared_runtime(&root_bg, "aaa", "bbb")["revision"].is_null(),
                    _ => {
                        let routes = NativeRoutes::with_store(Arc::new(UpdateStubStore))
                            .with_data_dir(root_bg.join("data"));
                        let mut payload = json!({"current": "1.0.0"});
                        enrich_with_apply_state(&routes, &mut payload);
                        payload.get("pending_restart").is_none()
                    }
                };
                let _ = tx.send(ok);
            });
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(ok) => assert!(ok, "FIFO {kind} must fall back to default"),
                Err(_) => {
                    let _ = open(
                        &fifo,
                        OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                        Mode::empty(),
                    );
                    let _ = rx.recv_timeout(Duration::from_secs(1));
                    panic!("update reader {kind} blocked on FIFO");
                }
            }
        }
    }
}
