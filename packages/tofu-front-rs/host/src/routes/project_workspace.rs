//! Native Rust handlers for project workspace lifecycle, file writing/uploading/
//! archive extraction, undo/redo/rescan, gitignore suggestions, git integration
//! control plane, and project coordination dispatch/batch/checker mutations
//! (mirrors `packages/tofu-front-rs/host/src/routes`, `packages/tofu-front-rs/host/src/routes`,
//! `packages/tofu-front-rs/host/src/routes`, and `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/project/status`
//! - `POST` `/api/v4/project/set`
//! - `PUT` `/api/v4/project/paths`
//! - `DELETE` `/api/v4/project`
//! - `POST` `/api/v4/project/rescan`
//! - `POST` `/api/v4/project/rmdir`
//! - `POST` `/api/v4/project/write`
//! - `POST` `/api/v4/project/write-approval`
//! - `POST` `/api/v4/project/undo`
//! - `POST` `/api/v4/project/redo`
//! - `GET` / `HEAD` `/api/v4/project/gitignore/suggestions`
//! - `POST` `/api/v4/project/gitignore/accept`
//! - `POST` `/api/v4/project/gitignore/dismiss`
//! - `POST` `/api/v4/project/upload`
//! - `POST` `/api/v4/project/upload-archive`
//! - `GET` / `HEAD` `/api/v4/project/integration/status`
//! - `POST` `/api/v4/project/integration/{create,register,checkpoint,submit,retry,discard,promote,reconcile-head,prune}`
//! - `POST` `/api/v4/project/brain/checkers/run`
//! - `POST` `/api/v4/project/coordination/assignments`
//! - `POST` `/api/v4/project/coordination/assignments/{dispatch,revoke,review,publish}`
//! - `POST` `/api/v4/project/coordination/responsibilities`
//! - `POST` `/api/v4/project/coordination/scope-changes`
//! - `POST` `/api/v4/project/coordination/scope-changes/retry`
//! - `POST` `/api/v4/project/coordination/batches`
//! - `POST` `/api/v4/project/coordination/batches/dispatch`

mod consultation;
#[cfg(unix)]
mod file_actions;
mod integration;
pub(super) use consultation::{
    read_assignment_history, read_batch_receipt, read_router_worker_summary,
};

pub(super) async fn resume_responsibility_publication(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    auth: &AuthContext,
    row: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(command) = row["commandId"].as_str().and_then(|id| id.parse().ok()) else {
        return v4_bad_request(
            method,
            "Invalid responsibility publication identity",
            path,
            request_id,
        );
    };
    let Some(request) = row["view"]["request"].as_object() else {
        return v4_bad_request(
            method,
            "Invalid responsibility publication request",
            path,
            request_id,
        );
    };
    let mut headers = HeaderMap::new();
    headers.insert("idempotency-key", command);
    consultation::responsibility::create(
        routes,
        method,
        path,
        &headers,
        auth,
        request.clone(),
        request_id,
    )
    .await
}

use crate::auth::AuthContext;
use crate::routes::multipart::{
    extract_zip_entry, multipart_boundary, parse_multipart, parse_zip_directory,
};
use crate::routes::{
    now_seconds, parse_json_body, query_param, random_hex, require_owner_id, require_principal,
    resolve_realpath_lexical, tenant_id_str, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_internal_error, v4_json_response, v4_not_found, v4_problem,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_ARCHIVE_FILES: usize = 2000;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECENT_PATHS_BATCH: usize = 20;
const MAX_RECENT_PATH_CHARS: usize = 4096;
pub(in crate::routes) const MAX_HUMAN_GATE_REQUEST_ID_LENGTH: usize = 128;
pub(in crate::routes) const GITIGNORE_REGISTRY_MAX_BASES: usize = 128;
const GITIGNORE_REGISTRY_TTL_S: f64 = 86_400.0;

const FORBIDDEN_RMDIR_ROOTS: [&str; 14] = [
    "/", "/etc", "/usr", "/bin", "/sbin", "/boot", "/sys", "/proc", "/dev", "/var", "/lib",
    "/lib32", "/lib64", "/root",
];

#[derive(Default, Clone)]
struct WorkspaceSnapshot {
    primary: Option<PathBuf>,
    extra_roots: Vec<PathBuf>,
    readonly_roots: HashSet<PathBuf>,
    file_count: usize,
    dir_count: usize,
    total_size: u64,
    languages: BTreeMap<String, usize>,
    scanned_at: f64,
    session_id: Option<String>,
    modifications_count: usize,
}

type GitignoreOwnerKey = (String, i64);

#[derive(Default)]
struct OwnerGitignoreState {
    registry: tofu_project::gitignore_suggest::GitignoreSuggestionRegistry,
    dismissed: HashMap<String, (u64, HashSet<String>)>,
    dismissed_seq: u64,
    last_used_seq: u64,
}

impl OwnerGitignoreState {
    fn dismissed_entry_mut(&mut self, base: String) -> &mut HashSet<String> {
        if !self.dismissed.contains_key(&base) {
            while self.dismissed.len() >= GITIGNORE_REGISTRY_MAX_BASES {
                let Some(evict_base) = self
                    .dismissed
                    .iter()
                    .min_by_key(|(_, (seq, _))| *seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.dismissed.remove(&evict_base);
            }
        }
        self.dismissed_seq = self.dismissed_seq.wrapping_add(1);
        let seq = self.dismissed_seq;
        let entry = self.dismissed.entry(base).or_default();
        entry.0 = seq;
        &mut entry.1
    }
}

#[derive(Default)]
struct GitignoreStateStore {
    next_seq: u64,
    entries: HashMap<GitignoreOwnerKey, OwnerGitignoreState>,
}

impl GitignoreStateStore {
    fn alloc_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn get_or_insert_mut(&mut self, key: GitignoreOwnerKey) -> &mut OwnerGitignoreState {
        if !self.entries.contains_key(&key) {
            // Evict-only retention bound reusing `GITIGNORE_REGISTRY_MAX_BASES`.
            while self.entries.len() >= GITIGNORE_REGISTRY_MAX_BASES {
                let Some(evict_key) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, state)| state.last_used_seq)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.entries.remove(&evict_key);
            }
        }
        let seq = self.alloc_seq();
        let entry = self.entries.entry(key).or_default();
        entry.last_used_seq = seq;
        entry
    }

    fn get_mut(&mut self, key: &GitignoreOwnerKey) -> Option<&mut OwnerGitignoreState> {
        let seq = self.next_seq.wrapping_add(1);
        let entry = self.entries.get_mut(key)?;
        self.next_seq = seq;
        entry.last_used_seq = seq;
        Some(entry)
    }
}

fn workspace_state() -> &'static Mutex<WorkspaceSnapshot> {
    static STATE: OnceLock<Mutex<WorkspaceSnapshot>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(WorkspaceSnapshot::default()))
}

fn gitignore_state() -> &'static Mutex<GitignoreStateStore> {
    static STATE: OnceLock<Mutex<GitignoreStateStore>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(GitignoreStateStore::default()))
}

fn owner_write_radar(owner_id: i64) -> std::sync::Arc<tofu_project::green_spine::IntegrationRadar> {
    static RADARS: OnceLock<
        Mutex<HashMap<i64, std::sync::Arc<tofu_project::green_spine::IntegrationRadar>>>,
    > = OnceLock::new();
    let map = RADARS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|p| p.into_inner());
    guard
        .entry(owner_id)
        .or_insert_with(|| {
            std::sync::Arc::new(tofu_project::green_spine::IntegrationRadar::default())
        })
        .clone()
}

fn expand_user_abs(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            PathBuf::from(home).join(rest)
        } else {
            PathBuf::from(trimmed)
        }
    } else if trimmed == "~" {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(trimmed))
    } else {
        PathBuf::from(trimmed)
    };
    let abs = if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(expanded)
    };
    resolve_realpath_lexical(&abs)
}

fn lang_for_ext(ext: &str) -> Option<&'static str> {
    match ext {
        "py" => Some("Python"),
        "rs" => Some("Rust"),
        "js" | "mjs" | "cjs" => Some("JavaScript"),
        "ts" | "tsx" => Some("TypeScript"),
        "go" => Some("Go"),
        "java" => Some("Java"),
        "c" | "h" => Some("C"),
        "cc" | "cpp" | "hpp" => Some("C++"),
        "md" => Some("Markdown"),
        "json" => Some("JSON"),
        "yaml" | "yml" => Some("YAML"),
        "toml" => Some("TOML"),
        "html" | "htm" => Some("HTML"),
        "css" => Some("CSS"),
        "sh" | "bash" => Some("Shell"),
        "tex" => Some("LaTeX"),
        _ => None,
    }
}

fn scan_project_bounded(root: &Path) -> (usize, usize, u64, BTreeMap<String, usize>) {
    let gitignored_top =
        tofu_project::gitignore_suggest::gitignore_dir_names(&root.to_string_lossy());
    let mut file_count = 0usize;
    let mut dir_count = 0usize;
    let mut total_size = 0u64;
    let mut langs: BTreeMap<String, usize> = BTreeMap::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        if depth > 6 || visited > 4000 {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > 4000 {
                break;
            }
            let name = entry.file_name();
            let name_s = name.to_string_lossy();
            if name_s.starts_with('.')
                || matches!(
                    name_s.as_ref(),
                    "node_modules" | "target" | "__pycache__" | ".venv" | "venv" | "dist"
                )
            {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                if depth == 0 && gitignored_top.contains(name_s.as_ref()) {
                    continue;
                }
                dir_count += 1;
                stack.push((entry.path(), depth + 1));
            } else if meta.is_file() {
                file_count += 1;
                total_size = total_size.saturating_add(meta.len());
                if let Some(ext) = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                {
                    if let Some(lang) = lang_for_ext(&ext) {
                        *langs.entry(lang.to_owned()).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    (file_count, dir_count, total_size, langs)
}

fn count_project_modifications(root: &Path) -> usize {
    let tofu_dir = root.join(".tofu");
    let journal = tofu_dir.join("modifications.journal");
    if let Ok(text) = fs::read_to_string(&journal) {
        let count = text.lines().filter(|line| !line.trim().is_empty()).count();
        if count > 0 {
            return count;
        }
    }
    let json_path = tofu_dir.join("modifications.json");
    if let Ok(text) = fs::read_to_string(&json_path) {
        if let Ok(val) = serde_json::from_str::<Value>(&text) {
            if let Some(arr) = val.as_array() {
                return arr.len();
            }
            if let Some(arr) = val.get("modifications").and_then(Value::as_array) {
                return arr.len();
            }
        }
    }
    0
}

/// Read the checked-out Git branch (or `detached@<sha7>`) by inspecting
/// `.git/HEAD` (or a linked worktree's `.git` `gitdir:` pointer) walking up
/// from `dir`. Pure filesystem read: zero subprocesses, never mutates the repo.
pub(crate) fn probe_git_branch(dir: &Path) -> Option<String> {
    let mut cur = Some(dir);
    let dot_git = loop {
        let d = cur?;
        let candidate = d.join(".git");
        if candidate.exists() {
            break candidate;
        }
        cur = d.parent();
    };
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let raw = std::fs::read_to_string(&dot_git).ok()?;
        let ptr = raw.trim().strip_prefix("gitdir:")?.trim();
        let ptr_path = Path::new(ptr);
        if ptr_path.is_absolute() {
            ptr_path.to_path_buf()
        } else {
            dot_git.parent()?.join(ptr_path)
        }
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let line = head.lines().next()?.trim();
    if let Some(rest) = line.strip_prefix("ref:") {
        let r = rest.trim();
        let branch = r
            .strip_prefix("refs/heads/")
            .or_else(|| r.strip_prefix("refs/"))
            .unwrap_or(r)
            .trim();
        return (!branch.is_empty()).then(|| branch.to_owned());
    }
    if line.len() >= 7 && line.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Some(format!("detached@{}", &line[..7]));
    }
    None
}

fn collect_git_branches(roots: &[(String, PathBuf)]) -> (Option<String>, Vec<Value>) {
    let mut primary_branch: Option<String> = None;
    let mut branches: Vec<Value> = Vec::new();
    for (idx, (display_path, fs_path)) in roots.iter().enumerate() {
        if let Some(branch) = probe_git_branch(fs_path) {
            if idx == 0 {
                primary_branch = Some(branch.clone());
            }
            branches.push(json!({
                "path": display_path,
                "branch": branch,
            }));
        }
    }
    (primary_branch, branches)
}

fn snapshot_to_json(snap: &WorkspaceSnapshot) -> Value {
    let mut probe_roots: Vec<(String, PathBuf)> = Vec::new();
    if let Some(ref p) = snap.primary {
        probe_roots.push((p.to_string_lossy().into_owned(), p.clone()));
    }
    for p in &snap.extra_roots {
        probe_roots.push((p.to_string_lossy().into_owned(), p.clone()));
    }
    let (git_branch, git_branches) = collect_git_branches(&probe_roots);
    let extra: Vec<Value> = snap
        .extra_roots
        .iter()
        .map(|p| {
            json!({
                "path": p.to_string_lossy(),
                "readOnly": snap.readonly_roots.contains(p),
            })
        })
        .collect();
    json!({
        "path": snap.primary.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "tree": Value::Null,
        "fileCount": snap.file_count,
        "dirCount": snap.dir_count,
        "totalSize": snap.total_size,
        "languages": snap.languages,
        "scannedAt": snap.scanned_at,
        "scanning": false,
        "scanProgress": "",
        "scanDetail": "",
        "sessionId": snap.session_id,
        "modificationsCount": snap.modifications_count,
        "extraRoots": extra,
        "gitBranch": git_branch,
        "gitBranches": git_branches,
    })
}

fn active_project_path_opt(explicit: &str) -> Option<PathBuf> {
    let t = explicit.trim();
    if !t.is_empty() {
        return Some(expand_user_abs(t));
    }
    workspace_state().lock().ok()?.primary.clone()
}

fn attached_root_for(snap: &WorkspaceSnapshot, candidate: &Path) -> Option<PathBuf> {
    let norm = resolve_realpath_lexical(candidate);
    let mut roots: Vec<&PathBuf> = Vec::new();
    if let Some(ref p) = snap.primary {
        roots.push(p);
    }
    for r in &snap.extra_roots {
        roots.push(r);
    }
    for r in roots {
        let base = resolve_realpath_lexical(r);
        if norm == base || norm.starts_with(&base) {
            return Some(base);
        }
    }
    None
}

fn safe_relative_join(root: &Path, rel: &str) -> Option<PathBuf> {
    let cleaned = rel.trim().replace('\\', "/");
    if cleaned.is_empty() || cleaned.contains('\0') {
        return None;
    }
    let p = Path::new(&cleaned);
    if p.is_absolute() {
        let resolved = resolve_realpath_lexical(p);
        let base = resolve_realpath_lexical(root);
        return (resolved == base || resolved.starts_with(&base)).then_some(resolved);
    }
    let mut out = resolve_realpath_lexical(root);
    for comp in p.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(out)
}

fn require_chat_scope(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope("chat")) {
        return Err(v4_forbidden(
            method,
            "Missing required scope: chat",
            path,
            request_id,
        ));
    }
    Ok(owner)
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        (method, path),
        (&Method::DELETE, "/api/v4/project")
            | (&Method::PUT, "/api/v4/project/paths")
            | (
                &Method::POST,
                "/api/v4/project/set"
                    | "/api/v4/project/rescan"
                    | "/api/v4/project/rmdir"
                    | "/api/v4/project/write"
                    | "/api/v4/project/write-approval"
                    | "/api/v4/project/undo"
                    | "/api/v4/project/redo"
                    | "/api/v4/project/gitignore/accept"
                    | "/api/v4/project/gitignore/dismiss"
                    | "/api/v4/project/upload"
                    | "/api/v4/project/upload-archive"
                    | "/api/v4/project/integration/create"
                    | "/api/v4/project/integration/register"
                    | "/api/v4/project/integration/checkpoint"
                    | "/api/v4/project/integration/submit"
                    | "/api/v4/project/integration/retry"
                    | "/api/v4/project/integration/discard"
                    | "/api/v4/project/integration/promote"
                    | "/api/v4/project/integration/reconcile-head"
                    | "/api/v4/project/integration/prune"
                    | "/api/v4/project/brain/checkers/run"
                    | "/api/v4/project/coordination/assignments"
                    | "/api/v4/project/coordination/assignments/dispatch"
                    | "/api/v4/project/coordination/assignments/revoke"
                    | "/api/v4/project/coordination/assignments/review"
                    | "/api/v4/project/coordination/assignments/publish"
                    | "/api/v4/project/coordination/responsibilities"
                    | "/api/v4/project/coordination/scope-changes"
                    | "/api/v4/project/coordination/scope-changes/retry"
                    | "/api/v4/project/coordination/batches"
                    | "/api/v4/project/coordination/batches/dispatch"
            )
    )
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
        (&Method::GET | &Method::HEAD, "/api/v4/project/status") => {
            handle_project_status(routes, method, path, query, headers, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/set") => {
            handle_project_set(method, path, headers, body, principal, request_id).await
        }
        (&Method::PUT, "/api/v4/project/paths") => {
            handle_project_paths(method, path, headers, body, principal, request_id).await
        }
        (&Method::DELETE, "/api/v4/project") => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if let Ok(mut guard) = workspace_state().lock() {
                guard.primary = None;
                guard.extra_roots.clear();
                guard.readonly_roots.clear();
                guard.file_count = 0;
                guard.dir_count = 0;
                guard.total_size = 0;
                guard.languages.clear();
                guard.scanned_at = 0.0;
                guard.session_id = None;
                guard.modifications_count = 0;
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({}),
                request_id,
            ))
        }
        (&Method::POST, "/api/v4/project/rescan") => {
            handle_project_rescan(method, path, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/rmdir") => {
            handle_project_rmdir(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/write") => {
            handle_project_write(routes, method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/write-approval") => {
            handle_write_approval(routes, method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/undo" | "/api/v4/project/redo") => {
            #[cfg(unix)]
            return Some(
                file_actions::handle(routes, method, path, headers, body, principal, request_id)
                    .await,
            );
            #[cfg(not(unix))]
            return Some(file_history_mutation_unsupported(method, path, request_id));
        }
        (&Method::GET | &Method::HEAD, "/api/v4/project/gitignore/suggestions") => {
            handle_gitignore_suggestions(method, path, query, headers, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/gitignore/accept") => {
            handle_gitignore_accept(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/gitignore/dismiss") => {
            handle_gitignore_dismiss(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/upload") => {
            handle_project_upload(method, path, headers, body, principal, request_id).await
        }
        (&Method::POST, "/api/v4/project/upload-archive") => {
            handle_project_upload_archive(method, path, headers, body, principal, request_id).await
        }
        (&Method::GET | &Method::HEAD, "/api/v4/project/integration/status") => {
            Some(integration::status(routes, method, path, query, principal, request_id).await)
        }
        (
            &Method::POST,
            "/api/v4/project/integration/create"
            | "/api/v4/project/integration/register"
            | "/api/v4/project/integration/discard"
            | "/api/v4/project/integration/checkpoint"
            | "/api/v4/project/integration/submit"
            | "/api/v4/project/integration/retry",
        ) => Some(
            integration::writer::mutate(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        (&Method::POST, "/api/v4/project/integration/prune") => Some(
            integration::repository::prune(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (
            &Method::POST,
            "/api/v4/project/integration/promote" | "/api/v4/project/integration/reconcile-head",
        ) => Some(
            integration::repository::update_refs(
                routes, method, path, headers, body, principal, request_id,
            )
            .await,
        ),
        (&Method::POST, "/api/v4/project/brain/checkers/run") => {
            handle_checker_run(routes, method, path, headers, body, principal, request_id).await
        }
        (
            &Method::POST,
            "/api/v4/project/coordination/assignments"
            | "/api/v4/project/coordination/assignments/dispatch"
            | "/api/v4/project/coordination/assignments/revoke"
            | "/api/v4/project/coordination/assignments/review"
            | "/api/v4/project/coordination/assignments/publish"
            | "/api/v4/project/coordination/responsibilities"
            | "/api/v4/project/coordination/scope-changes"
            | "/api/v4/project/coordination/scope-changes/retry"
            | "/api/v4/project/coordination/batches"
            | "/api/v4/project/coordination/batches/dispatch",
        ) => {
            handle_coordination_dispatch_post(
                routes, method, path, headers, body, principal, request_id,
            )
            .await
        }
        _ => None,
    }
}

async fn handle_project_status(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let conv_id = query_param(query, "conv_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    if !conv_id.is_empty() {
        let mut payload = Map::new();
        payload.insert("conv_id".to_owned(), Value::String(conv_id));
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        payload.insert("derive_messages".to_owned(), Value::Bool(false));
        let conv = match routes.query("conversation.get", payload).await {
            Ok(v) => v,
            Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
        };
        let settings = conv
            .as_object()
            .and_then(|o| o.get("metadata"))
            .and_then(Value::as_object)
            .and_then(|m| m.get("settings"))
            .and_then(Value::as_object);
        let mut roots: Vec<String> = Vec::new();
        if let Some(s) = settings {
            if let Some(pp) = s
                .get("projectPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|x| !x.is_empty())
            {
                roots.push(pp.to_owned());
            }
            if let Some(arr) = s.get("projectPaths").and_then(Value::as_array) {
                for item in arr {
                    if let Some(p) = item.as_str().map(str::trim).filter(|x| !x.is_empty()) {
                        if !roots.iter().any(|r| r == p) {
                            roots.push(p.to_owned());
                        }
                    }
                }
            }
        }
        let primary = roots.first().cloned();
        let extras: Vec<Value> = roots
            .iter()
            .skip(1)
            .map(|r| json!({"path": r, "readOnly": false}))
            .collect();
        let probe_roots: Vec<(String, PathBuf)> = roots
            .iter()
            .map(|r| (r.clone(), expand_user_abs(r)))
            .collect();
        let (
            file_count,
            dir_count,
            total_size,
            languages,
            scanned_at,
            modifications_count,
            git_branch,
            git_branches,
        ) = if let Some(ref primary_str) = primary {
            let primary_path = expand_user_abs(primary_str);
            let in_mem_mods = workspace_state()
                .lock()
                .ok()
                .filter(|g| g.primary.as_ref() == Some(&primary_path))
                .map(|g| g.modifications_count)
                .unwrap_or(0);
            if primary_path.is_dir() {
                let scan_path = primary_path.clone();
                let (fc, dc, sz, langs, disk_mods, gb, gbs) = crate::spawn_blocking(move || {
                    let (fc, dc, sz, langs) = scan_project_bounded(&scan_path);
                    let disk_mods = count_project_modifications(&scan_path);
                    let (gb, gbs) = collect_git_branches(&probe_roots);
                    (fc, dc, sz, langs, disk_mods, gb, gbs)
                })
                .await
                .unwrap_or_default();
                (
                    fc,
                    dc,
                    sz,
                    langs,
                    now_seconds(),
                    disk_mods.max(in_mem_mods),
                    gb,
                    gbs,
                )
            } else {
                (0, 0, 0, BTreeMap::new(), 0.0, in_mem_mods, None, Vec::new())
            }
        } else {
            (0, 0, 0, BTreeMap::new(), 0.0, 0, None, Vec::new())
        };
        return Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "path": primary,
                "tree": null,
                "fileCount": file_count,
                "dirCount": dir_count,
                "totalSize": total_size,
                "languages": languages,
                "scannedAt": scanned_at,
                "scanning": false,
                "scanProgress": "",
                "scanDetail": "",
                "sessionId": null,
                "modificationsCount": modifications_count,
                "extraRoots": extras,
                "gitBranch": git_branch,
                "gitBranches": git_branches,
            }),
            request_id,
        ));
    }
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    Some(v4_conditional_read_response(
        method,
        headers,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_set(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let raw_path = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw_path.is_empty() {
        return Some(v4_bad_request(method, "No path provided", path, request_id));
    }
    let abs = expand_user_abs(raw_path);
    if !abs.is_dir() {
        return Some(v4_bad_request(
            method,
            &format!("Directory not found: {}", abs.display()),
            path,
            request_id,
        ));
    }
    let abs_clone = abs.clone();
    let (file_count, dir_count, total_size, languages, disk_mods) =
        crate::spawn_blocking(move || {
            let (fc, dc, sz, langs) = scan_project_bounded(&abs_clone);
            let disk_mods = count_project_modifications(&abs_clone);
            (fc, dc, sz, langs, disk_mods)
        })
        .await
        .unwrap_or_default();
    let sid = random_hex(8).ok();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.primary = Some(abs);
        guard.extra_roots.clear();
        guard.readonly_roots.clear();
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.session_id = sid;
        guard.modifications_count = disk_mods;
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_paths(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["paths", "readOnlyPaths", "recentPaths"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let Some(paths_arr) = parsed.get("paths").and_then(Value::as_array) else {
        return Some(v4_bad_request(
            method,
            "Provide a \"paths\" array with at least one directory",
            path,
            request_id,
        ));
    };
    if paths_arr.is_empty() || !paths_arr.iter().all(Value::is_string) {
        return Some(v4_bad_request(
            method,
            "Provide a \"paths\" array with at least one directory",
            path,
            request_id,
        ));
    }
    let raw_paths: Vec<&str> = paths_arr.iter().filter_map(Value::as_str).collect();
    if let Some(ro_val) = parsed.get("readOnlyPaths").and_then(Value::as_array) {
        if ro_val.iter().any(|v| !v.is_null() && !v.is_string()) {
            return Some(v4_bad_request(
                method,
                "readOnlyPaths must contain only paths",
                path,
                request_id,
            ));
        }
    }
    if let Some(rp_val) = parsed.get("recentPaths") {
        let Some(rp_arr) = rp_val.as_array() else {
            return Some(v4_bad_request(
                method,
                &format!("recentPaths must contain at most {MAX_RECENT_PATHS_BATCH} paths"),
                path,
                request_id,
            ));
        };
        if rp_arr.len() > MAX_RECENT_PATHS_BATCH {
            return Some(v4_bad_request(
                method,
                &format!("recentPaths must contain at most {MAX_RECENT_PATHS_BATCH} paths"),
                path,
                request_id,
            ));
        }
        for item in rp_arr {
            let Some(s) = item.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "recentPaths must be a bounded subset of paths",
                    path,
                    request_id,
                ));
            };
            if s.is_empty() || s.len() > MAX_RECENT_PATH_CHARS || !raw_paths.contains(&s) {
                return Some(v4_bad_request(
                    method,
                    "recentPaths must be a bounded subset of paths",
                    path,
                    request_id,
                ));
            }
        }
    }
    let mut resolved: Vec<PathBuf> = Vec::new();
    for raw in &raw_paths {
        let abs = expand_user_abs(raw);
        if !abs.is_dir() {
            return Some(v4_bad_request(
                method,
                &format!("Directory not found: {}", abs.display()),
                path,
                request_id,
            ));
        }
        if !resolved.contains(&abs) {
            resolved.push(abs);
        }
    }
    let readonly_set: HashSet<PathBuf> = parsed
        .get("readOnlyPaths")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(expand_user_abs)
                .collect()
        })
        .unwrap_or_default();

    let primary = resolved[0].clone();
    let extras = resolved[1..].to_vec();
    let primary_clone = primary.clone();
    let (file_count, dir_count, total_size, languages, disk_mods) =
        crate::spawn_blocking(move || {
            let (fc, dc, sz, langs) = scan_project_bounded(&primary_clone);
            let disk_mods = count_project_modifications(&primary_clone);
            (fc, dc, sz, langs, disk_mods)
        })
        .await
        .unwrap_or_default();
    let sid = random_hex(8).ok();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.primary = Some(primary);
        guard.extra_roots = extras;
        guard.readonly_roots = readonly_set;
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.session_id = sid;
        guard.modifications_count = disk_mods;
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_rescan(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let primary = workspace_state()
        .lock()
        .ok()
        .and_then(|g| g.primary.clone());
    let Some(root) = primary else {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({}),
            request_id,
        ));
    };
    let root_clone = root.clone();
    let (file_count, dir_count, total_size, languages) =
        crate::spawn_blocking(move || scan_project_bounded(&root_clone))
            .await
            .unwrap_or_default();
    let snap = {
        let Ok(mut guard) = workspace_state().lock() else {
            return Some(v4_internal_error(
                method,
                "workspace lock poisoned",
                path,
                request_id,
            ));
        };
        guard.file_count = file_count;
        guard.dir_count = dir_count;
        guard.total_size = total_size;
        guard.languages = languages;
        guard.scanned_at = now_seconds();
        guard.clone()
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &snapshot_to_json(&snap),
        request_id,
    ))
}

async fn handle_project_rmdir(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let raw = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if raw.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let target = expand_user_abs(raw);
    let target_str = target.to_string_lossy().into_owned();
    if FORBIDDEN_RMDIR_ROOTS.contains(&target_str.as_str()) {
        return Some(v4_bad_request(
            method,
            "Refusing to remove protected system directory",
            path,
            request_id,
        ));
    }
    if let Ok(guard) = workspace_state().lock() {
        if guard.primary.as_ref() == Some(&target) || guard.extra_roots.contains(&target) {
            return Some(v4_bad_request(
                method,
                "Cannot delete an active workspace root",
                path,
                request_id,
            ));
        }
    }
    if !target.is_dir() {
        return Some(v4_bad_request(
            method,
            &format!("Directory not found: {target_str}"),
            path,
            request_id,
        ));
    }
    let Some(parent) = target.parent().map(Path::to_path_buf) else {
        return Some(v4_bad_request(
            method,
            "Refusing to remove root directory",
            path,
            request_id,
        ));
    };
    let leaf = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "folder".to_owned());
    let trash_dir = parent.join(".tofu_trash");
    let ts = now_seconds() as i64;
    let dst = trash_dir.join(format!("{leaf}_{ts}"));
    let target_clone = target.clone();
    let dst_clone = dst.clone();
    let moved = crate::spawn_blocking(move || -> Result<(), String> {
        fs::create_dir_all(&trash_dir).map_err(|e| e.to_string())?;
        fs::rename(&target_clone, &dst_clone).map_err(|e| e.to_string())
    })
    .await;
    match moved {
        Ok(Ok(())) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "deleted": target_str,
                "trashPath": dst.to_string_lossy(),
            }),
            request_id,
        )),
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_project_write(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["content", "path"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let rel = parsed
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if rel.is_empty() {
        return Some(v4_bad_request(method, "path is required", path, request_id));
    }
    let content = parsed
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let Some(root) = snap.primary.clone() else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_bad_request(
            method,
            "Project root is read-only",
            path,
            request_id,
        ));
    }
    let Some(dest) = safe_relative_join(&root, &rel) else {
        return Some(v4_bad_request(
            method,
            "Path escapes active project root",
            path,
            request_id,
        ));
    };
    let created = !dest.exists();
    let lines = if content.is_empty() {
        0
    } else {
        content.lines().count()
    };
    let dest_str = dest.to_string_lossy().into_owned();
    let write_res = crate::spawn_blocking(move || -> Result<(), String> {
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(&dest, content.as_bytes()).map_err(|e| e.to_string())
    })
    .await;
    match write_res {
        Ok(Ok(())) => {
            if let Ok(mut guard) = workspace_state().lock() {
                if guard.primary.as_ref() == Some(&root) {
                    guard.modifications_count = guard.modifications_count.saturating_add(1);
                }
            }
            let conv_id_hdr = headers
                .get("x-tofu-conversation-id")
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let actor_id = conv_id_hdr
                .or_else(|| {
                    principal
                        .map(|p| p.key_id.as_str())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("workspace");
            let root_str = root.to_string_lossy().into_owned();
            if let Some(alert) = owner_write_radar(owner_id).record_touch(&root_str, actor_id, &rel)
            {
                routes.notify_project_path_overlap(
                    owner_id,
                    &alert.project_root,
                    &[alert.relative_path],
                    conv_id_hdr,
                );
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "ok": true,
                    "path": dest_str,
                    "created": created,
                    "lines": lines,
                }),
                request_id,
            ))
        }
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_write_approval(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["approvalId", "approved"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let approval_id = parsed
        .get("approvalId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if approval_id.is_empty() {
        return Some(v4_bad_request(method, "No approvalId", path, request_id));
    }
    if approval_id.chars().count() > MAX_HUMAN_GATE_REQUEST_ID_LENGTH {
        return Some(v4_bad_request(
            method,
            "approvalId exceeds maximum length",
            path,
            request_id,
        ));
    }
    let approved = match parsed.get("approved") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "'approved' must be a boolean",
                path,
                request_id,
            ));
        }
    };
    if let Some(execution) = routes.task_execution().cloned() {
        let decision_payload = json!({
            "kind": "write_approval",
            "approvalId": approval_id,
            "approved": approved,
        })
        .to_string();
        let result = crate::spawn_blocking(move || {
            execution.answer_human_guidance(owner_id, &approval_id, &decision_payload)
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The execution owner did not confirm the write approval.",
                path,
                request_id,
            ),
        });
    }
    Some(v4_not_found(
        method,
        "Approval not found or expired",
        path,
        request_id,
    ))
}

pub(super) fn file_history_mutation_unsupported(
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::NOT_IMPLEMENTED,
        "file_history_mutation_unsupported",
        "File history mutation requires the project journal and filesystem write authority",
        path,
        request_id,
    )
}

async fn handle_gitignore_suggestions(
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let owner_key = (tenant_id_str(principal), owner_id);
    let explicit = query_param(query, "projectPath").unwrap_or_default();
    let Some(proj) = active_project_path_opt(&explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let base_str = proj.to_string_lossy().into_owned();
    let base_for_probe = base_str.clone();
    let proj_for_probe = proj.clone();
    let now = now_seconds();
    let suggestions = crate::spawn_blocking(move || {
        let already_ignored: HashSet<String> =
            tofu_project::gitignore_suggest::gitignore_dir_names(&base_for_probe)
                .into_iter()
                .collect();
        let dismissed: HashSet<String> = gitignore_state()
            .lock()
            .ok()
            .and_then(|map| {
                map.entries
                    .get(&owner_key)
                    .and_then(|st| st.dismissed.get(&base_for_probe))
                    .map(|(_, set)| set.clone())
            })
            .unwrap_or_default();
        let mut excluded = already_ignored.clone();
        excluded.extend(dismissed.iter().cloned());
        let candidates = if proj_for_probe.is_dir() {
            tofu_project::gitignore_suggest::probe_top_dirs(&base_for_probe, &excluded)
        } else {
            Vec::new()
        };
        let Ok(mut states) = gitignore_state().lock() else {
            return Vec::new();
        };
        let owner_state = if candidates.is_empty() {
            let Some(existing) = states.get_mut(&owner_key) else {
                return Vec::new();
            };
            existing
        } else {
            states.get_or_insert_mut(owner_key)
        };
        if !candidates.is_empty() {
            owner_state.registry.record_candidates(
                &base_for_probe,
                &candidates,
                "workspace_probe",
                now,
                GITIGNORE_REGISTRY_MAX_BASES,
                GITIGNORE_REGISTRY_TTL_S,
            );
        }
        let stale: Vec<String> = already_ignored.into_iter().collect();
        if !stale.is_empty() {
            owner_state.registry.dismiss(&base_for_probe, &stale);
        }
        owner_state
            .registry
            .get_suggestions(&base_for_probe, now, GITIGNORE_REGISTRY_TTL_S)
            .into_iter()
            .filter(|item| !dismissed.contains(&item.dir))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "projectPath": base_str,
            "suggestions": suggestions,
        }),
        request_id,
    ))
}

async fn handle_gitignore_accept(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let owner_key = (tenant_id_str(principal), owner_id);
    let parsed = match parse_json_body(body, headers, false, false, Some(&["dirs", "projectPath"]))
    {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(proj) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(dirs) = parsed
        .get("dirs")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    };
    let req_dirs: Vec<String> = dirs
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if req_dirs.is_empty() {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    }
    let base_str = proj.to_string_lossy().into_owned();
    let now = now_seconds();
    let outcome = crate::spawn_blocking(move || {
        let already_ignored: HashSet<String> =
            tofu_project::gitignore_suggest::gitignore_dir_names(&base_str)
                .into_iter()
                .collect();
        let (valid, to_add, skipped_existing, unknown) = {
            let Ok(mut states) = gitignore_state().lock() else {
                return (Vec::new(), Vec::new(), Vec::new(), req_dirs);
            };
            if let Some(owner_state) = states.get_mut(&owner_key) {
                owner_state.registry.plan_accept(
                    &base_str,
                    &req_dirs,
                    now,
                    GITIGNORE_REGISTRY_TTL_S,
                    &already_ignored,
                )
            } else {
                tofu_project::gitignore_suggest::GitignoreSuggestionRegistry::default().plan_accept(
                    &base_str,
                    &req_dirs,
                    now,
                    GITIGNORE_REGISTRY_TTL_S,
                    &already_ignored,
                )
            }
        };
        let added = if to_add.is_empty() {
            Vec::new()
        } else {
            let entries: Vec<String> = to_add.iter().map(|d| format!("{d}/")).collect();
            tofu_project::context_core::ensure_gitignored(
                &base_str,
                &entries,
                "Added by ToFu (suggested ignored directories)",
            )
            .map(|written| {
                written
                    .into_iter()
                    .map(|entry| entry.trim_end_matches('/').to_owned())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
        };
        if !valid.is_empty() {
            if let Ok(mut states) = gitignore_state().lock() {
                if let Some(owner_state) = states.get_mut(&owner_key) {
                    let mut settled = skipped_existing.clone();
                    settled.extend(added.iter().cloned());
                    if !settled.is_empty() {
                        owner_state.registry.dismiss(&base_str, &settled);
                    }
                }
            }
        }
        (valid, added, skipped_existing, unknown)
    })
    .await;
    let Ok((_valid, added, skipped_existing, unknown)) = outcome else {
        return Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        ));
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "added": added,
            "skipped_existing": skipped_existing,
            "unknown": unknown,
        }),
        request_id,
    ))
}

async fn handle_gitignore_dismiss(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let owner_key = (tenant_id_str(principal), owner_id);
    let parsed = match parse_json_body(body, headers, false, false, Some(&["dirs", "projectPath"]))
    {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed
        .get("projectPath")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(proj) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(dirs) = parsed
        .get("dirs")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    else {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    };
    let req_dirs: Vec<String> = dirs
        .iter()
        .filter_map(Value::as_str)
        .map(|s| s.trim().trim_end_matches('/').to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    if req_dirs.is_empty() {
        return Some(v4_bad_request(
            method,
            "dirs must be a non-empty list",
            path,
            request_id,
        ));
    }
    let base_str = proj.to_string_lossy().into_owned();
    let now = now_seconds();
    let removed = {
        let Ok(mut states) = gitignore_state().lock() else {
            return Some(v4_internal_error(
                method,
                "gitignore lock poisoned",
                path,
                request_id,
            ));
        };
        let owner_state = states.get_or_insert_mut(owner_key);
        let before: HashSet<String> = owner_state
            .registry
            .get_suggestions(&base_str, now, GITIGNORE_REGISTRY_TTL_S)
            .into_iter()
            .map(|item| item.dir)
            .collect();
        let _ = owner_state.registry.dismiss(&base_str, &req_dirs);
        let mut removed_names = Vec::new();
        let mut to_record = Vec::new();
        for dir in req_dirs {
            if before.contains(&dir) {
                removed_names.push(dir.clone());
            }
            if !dir.contains('/') && !dir.starts_with('.') {
                to_record.push(dir);
            }
        }
        if !to_record.is_empty() {
            let dismissed_entry = owner_state.dismissed_entry_mut(base_str);
            dismissed_entry.extend(to_record);
        }
        removed_names
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "removed": removed }),
        request_id,
    ))
}

fn pick_unique_file_path(dir: &Path, leaf: &str) -> (PathBuf, bool) {
    let first = dir.join(leaf);
    if !first.exists() {
        return (first, false);
    }
    let p = Path::new(leaf);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(leaf);
    let ext = p.extension().and_then(|e| e.to_str());
    for n in 1..=9999 {
        let cand_name = match ext {
            Some(e) => format!("{stem}_{n}.{e}"),
            None => format!("{stem}_{n}"),
        };
        let cand = dir.join(cand_name);
        if !cand.exists() {
            return (cand, true);
        }
    }
    (dir.join(format!("{leaf}_{}", now_seconds() as i64)), true)
}

async fn handle_project_upload(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if multipart_boundary(headers).is_none() {
        return Some(v4_bad_request(method, "No file", path, request_id));
    }
    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => return Some(v4_bad_request(method, "No file", path, request_id)),
    };
    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file", path, request_id));
    };
    let dest_dir = parts
        .iter()
        .find(|p| p.name == "dir")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let name_override = parts
        .iter()
        .find(|p| p.name == "name")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let raw_name = if !name_override.is_empty() {
        name_override
    } else {
        file_part.filename.clone().unwrap_or_default()
    };
    let leaf = raw_name
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        return Some(v4_bad_request(method, "No filename", path, request_id));
    }
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let parent = if !dest_dir.is_empty() {
        expand_user_abs(&dest_dir)
    } else if let Some(ref p) = snap.primary {
        p.clone()
    } else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(root) = attached_root_for(&snap, &parent) else {
        return Some(v4_bad_request(
            method,
            "Destination is not inside any attached workspace folder",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_bad_request(
            method,
            "Destination workspace root is read-only",
            path,
            request_id,
        ));
    }
    let data = file_part.data.clone();
    let bytes_written = data.len();
    let write_res = crate::spawn_blocking(move || -> Result<(PathBuf, bool), String> {
        fs::create_dir_all(&parent).map_err(|e| e.to_string())?;
        let (target, renamed) = pick_unique_file_path(&parent, &leaf);
        fs::write(&target, &data).map_err(|e| e.to_string())?;
        Ok((target, renamed))
    })
    .await;
    match write_res {
        Ok(Ok((target, renamed))) => Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "bytesWritten": bytes_written,
                "renamed": renamed,
            }),
            request_id,
        )),
        Ok(Err(err)) => Some(v4_bad_request(method, &err, path, request_id)),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_project_upload_archive(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if require_owner_id(principal).is_none() {
        return Some(v4_unauthorized(method, path, request_id));
    }
    if multipart_boundary(headers).is_none() {
        return Some(v4_bad_request(method, "No file", path, request_id));
    }
    let parts = match parse_multipart(headers, body) {
        Ok(p) => p,
        Err(_) => return Some(v4_bad_request(method, "No file", path, request_id)),
    };
    let Some(file_part) = parts.iter().find(|p| p.name == "file") else {
        return Some(v4_bad_request(method, "No file", path, request_id));
    };
    let dest_dir = parts
        .iter()
        .find(|p| p.name == "dir")
        .and_then(|p| std::str::from_utf8(&p.data).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let archive_name = file_part
        .filename
        .as_deref()
        .unwrap_or("archive.zip")
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or("archive.zip")
        .to_owned();
    let snap = workspace_state()
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let parent = if !dest_dir.is_empty() {
        expand_user_abs(&dest_dir)
    } else if let Some(ref p) = snap.primary {
        p.clone()
    } else {
        return Some(v4_bad_request(
            method,
            "No active project",
            path,
            request_id,
        ));
    };
    let Some(root) = attached_root_for(&snap, &parent) else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "path-invalid",
            "Destination is not inside any attached workspace folder. Add it as a project folder first, then drop.",
            path,
            request_id,
        ));
    };
    if snap.readonly_roots.contains(&root) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "path-invalid",
            "Destination workspace root is read-only",
            path,
            request_id,
        ));
    }
    let raw_zip = file_part.data.clone();
    let entries = match parse_zip_directory(&raw_zip, MAX_ARCHIVE_FILES, MAX_ARCHIVE_BYTES) {
        Ok(e) => e,
        Err(err) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                &err,
                path,
                request_id,
            ));
        }
    };
    if entries.is_empty() {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "archive-empty",
            "Archive contains no files",
            path,
            request_id,
        ));
    }
    // Reject encrypted entries or symlinks (POSIX mode 0o120000) before writing anything.
    for entry in &entries {
        if entry.flag_bits & 1 != 0 {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                "Encrypted ZIP entries are not supported",
                path,
                request_id,
            ));
        }
        if (entry.posix_mode & 0o170000) == 0o120000 {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "archive-invalid",
                "Symbolic links in archive are rejected",
                path,
                request_id,
            ));
        }
    }

    let stem = Path::new(&archive_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("archive")
        .to_owned();
    let root_str = root.to_string_lossy().into_owned();
    let extracted = crate::spawn_blocking(move || -> Result<Value, String> {
        let (target_dir, _) = pick_unique_file_path(&parent, &stem);
        fs::create_dir_all(&target_dir).map_err(|e| e.to_string())?;
        let mut files_written = 0usize;
        let mut bytes_written = 0usize;
        let mut tex_candidates: Vec<String> = Vec::new();
        for entry in &entries {
            if entry.is_dir {
                continue;
            }
            let Some(out_path) = safe_relative_join(&target_dir, &entry.filename) else {
                return Err(format!("Unsafe archive entry path: {}", entry.filename));
            };
            let content = extract_zip_entry(&raw_zip, entry, MAX_ARCHIVE_BYTES)?;
            if bytes_written.saturating_add(content.len()) > MAX_ARCHIVE_BYTES {
                return Err("Archive exceeds maximum unpacked size".to_owned());
            }
            if let Some(p) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
                fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            fs::write(&out_path, &content).map_err(|e| e.to_string())?;
            files_written += 1;
            bytes_written += content.len();
            if entry.filename.to_ascii_lowercase().ends_with(".tex") && tex_candidates.len() < 16 {
                let head_len = content.len().min(8192);
                let head = String::from_utf8_lossy(&content[..head_len]);
                if head.contains("\\documentclass") {
                    tex_candidates.push(entry.filename.clone());
                }
            }
        }
        Ok(json!({
            "ok": true,
            "action": "upload_archive",
            "root": root_str,
            "directory": target_dir.to_string_lossy(),
            "files": files_written,
            "bytesWritten": bytes_written,
            "texMainCandidates": tex_candidates,
        }))
    })
    .await;
    match extracted {
        Ok(Ok(val)) => Some(v4_json_response(method, StatusCode::OK, &val, request_id)),
        Ok(Err(err)) => Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "archive-invalid",
            &err,
            path,
            request_id,
        )),
        Err(_) => Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        )),
    }
}

async fn handle_checker_run(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["checkerId", "path", "version", "workId"]),
    ) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let explicit = parsed.get("path").and_then(Value::as_str).unwrap_or("");
    let Some(project) = active_project_path_opt(explicit) else {
        return Some(v4_bad_request(
            method,
            "No active project path",
            path,
            request_id,
        ));
    };
    let checker_id = parsed
        .get("checkerId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if checker_id.is_empty() || checker_id.chars().count() > 128 {
        return Some(v4_bad_request(
            method,
            "A valid checkerId is required",
            path,
            request_id,
        ));
    }
    let Some(version) = parsed
        .get("version")
        .and_then(Value::as_i64)
        .filter(|version| *version > 0)
    else {
        return Some(v4_bad_request(
            method,
            "A positive checker version is required",
            path,
            request_id,
        ));
    };
    let work = match parsed.get("workId") {
        None => "",
        Some(Value::String(work)) if work.chars().count() <= 128 => work,
        _ => return Some(v4_bad_request(method, "Invalid workId", path, request_id)),
    };
    let project_key = project.to_string_lossy().into_owned();
    let projection = match super::projects::read_brain_projection(routes, owner, &project_key).await
    {
        Ok(projection) => projection,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let definition = projection
        .get("checkers")
        .and_then(Value::as_array)
        .and_then(|checkers| {
            checkers
                .iter()
                .find(|checker| checker["checkerId"] == checker_id && checker["version"] == version)
        });
    let Some(definition) = definition else {
        return Some(v4_bad_request(
            method,
            "Unknown checker version",
            path,
            request_id,
        ));
    };
    let definition =
        match tofu_turn_lifecycle::project_domain::validate_checker_definition(definition) {
            Ok(definition) => definition,
            Err(_) => {
                return Some(v4_internal_error(
                    method,
                    "project_checker_definition_invalid",
                    path,
                    request_id,
                ))
            }
        };
    let Some(port) = routes.task_execution().cloned() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "project_checker_unavailable",
            "The native project checker service is unavailable",
            path,
            request_id,
        ));
    };
    let label = definition["label"].clone();
    let outcome =
        crate::spawn_blocking(move || port.run_project_checker(owner, &project, &definition)).await;
    let mut result = match outcome {
        Ok(Ok(Value::Object(result))) => result,
        Ok(Err(error)) => {
            return Some(v4_problem_with_code(
                method,
                error.status,
                &error.code,
                &error.detail,
                path,
                request_id,
            ))
        }
        _ => {
            return Some(v4_internal_error(
                method,
                "project_checker_result_invalid",
                path,
                request_id,
            ))
        }
    };
    result.extend(Map::from_iter([
        ("checker_id".into(), json!(checker_id)),
        ("version".into(), json!(version)),
        ("label".into(), label),
        ("work_id".into(), json!(work)),
        ("reason".into(), json!("manual")),
        ("timestamp".into(), json!((now_seconds() * 1000.0) as u64)),
    ]));
    let result =
        tofu_turn_lifecycle::domain_batch2_ops::build_checker_result(&Value::Object(result));
    let Ok(id) = random_hex(16) else {
        return Some(v4_internal_error(
            method,
            "internal_error",
            path,
            request_id,
        ));
    };
    let saved = super::projects::brain_command(
        routes,
        "project_brain.checker.result",
        &project_key,
        owner,
        format!("project-checker-run:{id}"),
        Map::from_iter([("result".into(), result.clone())]),
    )
    .await;
    Some(match saved {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"result":result}),
            request_id,
        ),
        Err(error) => v4_storage_problem(method, &error, path, request_id, false),
    })
}

async fn handle_coordination_dispatch_post(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if let Err(resp) = require_chat_scope(method, path, principal, request_id) {
        return Some(resp);
    }
    enum CoordinationDispatchRoute {
        Authorize,
        DispatchAssignment,
        RevokeAssignment,
        ReviewAssignment,
        PublishAssignment,
        CreateResponsibility,
        ScopeChange,
        DispatchBatch,
    }
    let (route, allowed, required): (CoordinationDispatchRoute, &[&str], &[&str]) = match path {
        "/api/v4/project/coordination/assignments" => (
            CoordinationDispatchRoute::Authorize,
            &[
                "acceptance",
                "attachments",
                "authorizationSource",
                "brief",
                "budget",
                "coordinatorId",
                "coordinatorWake",
                "delegation",
                "delegationInputHash",
                "dependencies",
                "model",
                "profile",
                "projectPath",
                "recipientId",
                "reworkOf",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "recipientId",
                "authorizationSource",
                "brief",
                "model",
                "budget",
            ],
        ),
        "/api/v4/project/coordination/assignments/dispatch" => (
            CoordinationDispatchRoute::DispatchAssignment,
            &["assignmentId", "projectPath"],
            &["projectPath", "assignmentId"],
        ),
        "/api/v4/project/coordination/assignments/revoke" => (
            CoordinationDispatchRoute::RevokeAssignment,
            &["assignmentId", "expectedRevision", "projectPath"],
            &["projectPath", "assignmentId", "expectedRevision"],
        ),
        "/api/v4/project/coordination/assignments/review" => (
            CoordinationDispatchRoute::ReviewAssignment,
            &[
                "assignmentId",
                "decision",
                "expectedRevision",
                "note",
                "projectPath",
                "resultRevision",
            ],
            &[
                "projectPath",
                "assignmentId",
                "expectedRevision",
                "decision",
                "note",
                "resultRevision",
            ],
        ),
        "/api/v4/project/coordination/assignments/publish" => (
            CoordinationDispatchRoute::PublishAssignment,
            &[
                "assignmentId",
                "expectedCheckpointSha",
                "expectedRevision",
                "projectPath",
                "resultRevision",
            ],
            &[
                "projectPath",
                "assignmentId",
                "expectedRevision",
                "resultRevision",
                "expectedCheckpointSha",
            ],
        ),
        "/api/v4/project/coordination/responsibilities" => (
            CoordinationDispatchRoute::CreateResponsibility,
            &[
                "allowance",
                "assignment",
                "name",
                "perRunSeconds",
                "projectPath",
                "trigger",
            ],
            &[
                "projectPath",
                "name",
                "assignment",
                "trigger",
                "allowance",
                "perRunSeconds",
            ],
        ),
        "/api/v4/project/coordination/scope-changes" => (
            CoordinationDispatchRoute::ScopeChange,
            &[
                "authorizationSource",
                "coordinatorId",
                "kind",
                "note",
                "projectPath",
                "targets",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "authorizationSource",
                "kind",
                "note",
                "targets",
            ],
        ),
        "/api/v4/project/coordination/scope-changes/retry" => (
            CoordinationDispatchRoute::ScopeChange,
            &["changeId", "projectPath"],
            &["projectPath", "changeId"],
        ),
        "/api/v4/project/coordination/batches" => (
            CoordinationDispatchRoute::Authorize,
            &[
                "authorizationSource",
                "budget",
                "coordinatorId",
                "objective",
                "projectPath",
                "workers",
            ],
            &[
                "projectPath",
                "coordinatorId",
                "authorizationSource",
                "objective",
                "budget",
                "workers",
            ],
        ),
        "/api/v4/project/coordination/batches/dispatch" => (
            CoordinationDispatchRoute::DispatchBatch,
            &["batchId", "projectPath"],
            &["projectPath", "batchId"],
        ),
        _ => return None,
    };
    let parsed = match parse_json_body(body, headers, true, true, Some(allowed)) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    for req_key in required {
        match parsed.get(*req_key) {
            None | Some(Value::Null) => {
                return Some(v4_bad_request(
                    method,
                    &format!("'{req_key}' is a required property"),
                    path,
                    request_id,
                ));
            }
            Some(Value::String(s))
                if s.trim().is_empty()
                    && !(path == "/api/v4/project/coordination/assignments/review"
                        && *req_key == "note") =>
            {
                return Some(v4_bad_request(
                    method,
                    &format!("'{req_key}' must be non-empty"),
                    path,
                    request_id,
                ));
            }
            _ => {}
        }
    }
    let auth = match require_principal(principal, method, path, request_id) {
        Ok(auth) => auth,
        Err(resp) => return Some(resp),
    };
    let response = match route {
        CoordinationDispatchRoute::DispatchAssignment => {
            consultation::dispatch(
                routes,
                method,
                path,
                auth,
                &parsed,
                "assignmentId",
                false,
                request_id,
            )
            .await
        }
        CoordinationDispatchRoute::DispatchBatch => {
            consultation::dispatch(
                routes, method, path, auth, &parsed, "batchId", true, request_id,
            )
            .await
        }
        CoordinationDispatchRoute::ReviewAssignment => {
            consultation::review(routes, method, path, auth, &parsed, request_id).await
        }
        CoordinationDispatchRoute::PublishAssignment => {
            consultation::publication::publish(routes, method, path, auth, &parsed, request_id)
                .await
        }
        CoordinationDispatchRoute::RevokeAssignment => {
            consultation::revoke(routes, method, path, auth, &parsed, request_id).await
        }
        CoordinationDispatchRoute::ScopeChange => {
            consultation::scope_change::write(
                routes, method, path, headers, auth, parsed, request_id,
            )
            .await
        }
        CoordinationDispatchRoute::CreateResponsibility => {
            consultation::responsibility::create(
                routes, method, path, headers, auth, parsed, request_id,
            )
            .await
        }
        CoordinationDispatchRoute::Authorize => {
            consultation::authorize(routes, method, path, headers, auth, parsed, request_id).await
        }
    };
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;

    fn test_principal(owner_id: i64, tenant_id: Option<&str>) -> AuthContext {
        AuthContext {
            key_id: format!("k-{owner_id}"),
            name: format!("user-{owner_id}"),
            scopes: BTreeSet::from(["chat".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: tenant_id.is_none(),
            owner_user_id: Some(owner_id),
            account_user_id: format!("acct-{owner_id}"),
            tenant_id: tenant_id.map(str::to_owned),
        }
    }

    async fn read_json(resp: Response<BoxBody>) -> (StatusCode, Value) {
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn gitignore_state_isolates_same_owner_across_tenants() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let big = repo.join("dismiss_me_dir");
        std::fs::create_dir_all(&big).unwrap();
        for i in 0..1005 {
            std::fs::write(big.join(format!("f_{i}.dat")), b"x").unwrap();
        }
        let repo_str = repo.to_string_lossy().into_owned();
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("projectPath", &repo_str)
            .finish();

        let owner_id = 88_101;
        let tenant_a = test_principal(owner_id, Some("tenant-a"));
        let tenant_b = test_principal(owner_id, Some("tenant-b"));

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::header::HeaderValue::from_static("application/json"),
        );

        let (st, _) = read_json(
            handle_gitignore_suggestions(
                &Method::GET,
                "/api/v4/project/gitignore/suggestions",
                Some(&query),
                &HeaderMap::new(),
                Some(&tenant_a),
                "req-gi-1",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let dismiss_body = serde_json::to_vec(&json!({
            "projectPath": repo_str,
            "dirs": ["dismiss_me_dir"],
        }))
        .unwrap();
        let (st, _) = read_json(
            handle_gitignore_dismiss(
                &Method::POST,
                "/api/v4/project/gitignore/dismiss",
                &headers,
                &dismiss_body,
                Some(&tenant_a),
                "req-gi-2",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);

        let (st, body_a) = read_json(
            handle_gitignore_suggestions(
                &Method::GET,
                "/api/v4/project/gitignore/suggestions",
                Some(&query),
                &HeaderMap::new(),
                Some(&tenant_a),
                "req-gi-3",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            body_a["data"]["suggestions"].as_array().unwrap().is_empty(),
            "tenant A should no longer see dismissed dir: {body_a}"
        );

        let (st, body_b) = read_json(
            handle_gitignore_suggestions(
                &Method::GET,
                "/api/v4/project/gitignore/suggestions",
                Some(&query),
                &HeaderMap::new(),
                Some(&tenant_b),
                "req-gi-4",
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        let dirs_b: Vec<&str> = body_b["data"]["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v["dir"].as_str())
            .collect();
        assert_eq!(
            dirs_b,
            vec!["dismiss_me_dir"],
            "tenant B with same owner_id must not share tenant A's dismissed gitignore state"
        );
    }

    #[test]
    fn gitignore_state_store_evicts_oldest_beyond_retention_cap() {
        let mut store = GitignoreStateStore::default();
        for i in 0..=GITIGNORE_REGISTRY_MAX_BASES {
            store.get_or_insert_mut(("t".to_owned(), i as i64));
        }
        assert_eq!(store.entries.len(), GITIGNORE_REGISTRY_MAX_BASES);
        assert!(!store.entries.contains_key(&("t".to_owned(), 0)));
        assert!(store
            .entries
            .contains_key(&("t".to_owned(), GITIGNORE_REGISTRY_MAX_BASES as i64)));

        let owner_state = store.get_or_insert_mut(("t".to_owned(), 1));
        for i in 0..=GITIGNORE_REGISTRY_MAX_BASES {
            owner_state
                .dismissed_entry_mut(format!("/repo/{i}"))
                .insert("cache".to_owned());
        }
        assert_eq!(owner_state.dismissed.len(), GITIGNORE_REGISTRY_MAX_BASES);
        assert!(!owner_state.dismissed.contains_key("/repo/0"));
    }

    #[test]
    fn probe_git_branch_reads_branch_detached_worktree_and_snapshot_fields() {
        let tmp = tempfile::tempdir().unwrap();

        // 1. Standard .git/HEAD symbolic ref (including nested subdirectory).
        let repo = tmp.path().join("repo");
        let nested = repo.join("packages/app");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feat/wave2\n").unwrap();
        assert_eq!(probe_git_branch(&repo).as_deref(), Some("feat/wave2"));
        assert_eq!(probe_git_branch(&nested).as_deref(), Some("feat/wave2"));

        // 2. Detached HEAD commit SHA.
        let detached = tmp.path().join("detached");
        std::fs::create_dir_all(detached.join(".git")).unwrap();
        std::fs::write(
            detached.join(".git/HEAD"),
            "0123456789abcdef0123456789abcdef01234567\n",
        )
        .unwrap();
        assert_eq!(
            probe_git_branch(&detached).as_deref(),
            Some("detached@0123456")
        );

        // 3. Linked git worktree (.git file with relative gitdir pointer).
        let wt_gitdir = tmp.path().join("main-repo/.git/worktrees/wt1");
        let wt = tmp.path().join("wt1");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt_gitdir.join("HEAD"), "ref: refs/heads/fix/trust\n").unwrap();
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(probe_git_branch(&wt).as_deref(), Some("fix/trust"));

        // 4. Non-git directory returns None.
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(probe_git_branch(&plain), None);

        // 5. snapshot_to_json exposes gitBranch + gitBranches across primary & extra roots.
        let snap = WorkspaceSnapshot {
            primary: Some(repo.clone()),
            extra_roots: vec![wt.clone()],
            ..Default::default()
        };
        let payload = snapshot_to_json(&snap);
        assert_eq!(payload["gitBranch"], "feat/wave2");
        assert_eq!(payload["gitBranches"].as_array().unwrap().len(), 2);
        assert_eq!(payload["gitBranches"][0]["branch"], "feat/wave2");
        assert_eq!(payload["gitBranches"][1]["branch"], "fix/trust");
    }
}
