//! Paper-centric project detection, showcase overview, quick-switcher list, and
//! authenticated workspace asset serving:
//! - `GET` / `HEAD` `/api/v4/projects/{project_id}/paper-overview`
//! - `GET` / `HEAD` `/api/v4/paper/projects`
//! - `GET` / `HEAD` `/api/v4/paper/project-asset`
//!
//! All handlers enforce owner/tenant authz (`AGENTS.md` Principle 1), refuse
//! symlinks and path escapes via `paper_root_dir` / `paper_safe_path`, execute
//! filesystem and optional git reads inside `spawn_blocking`, and contain zero
//! production `.unwrap()`s.

use super::*;
use crate::routes::{
    folders, is_personal_deployment, normalize_project_path, projects, router, tenant_id_str,
};
use base64::Engine as _;
use http::header::{HeaderName, CONTENT_SECURITY_POLICY, X_CONTENT_TYPE_OPTIONS};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use tofu_paper::project_overview::{
    analyze_paper_project_summary_with_manifest, analyze_paper_project_with_manifest,
    apply_manuscript_review, digest_watched_stamps, git_tracked_status_digest,
    git_untracked_files_digest, paper_asset_mime_type, stable_project_id, watched_stamps_unchanged,
    CachedReviewHint, PaperFileStamp, PaperOverviewInput, PaperProjectOverview,
    PaperProjectSummary, ProjectWatchManifest, RetainedBuildHint,
};

const MAX_PROJECT_ID_CHARS: usize = 4096;
const MAX_ASSET_REL_CHARS: usize = 1024;
const MAX_GIT_POINTER_BYTES: usize = 4096;
// Evict-only retention bounds (AGENTS.md Principle 3 — never admission limits).
const PAPER_PROJECT_CACHE_CAP: usize = 256;
const PAPER_TEXT_HASH_CACHE_CAP: usize = 256;
const REVIEW_VENUES: [&str; 10] = [
    "neurips", "iclr", "icml", "acl", "emnlp", "cvpr", "iccv", "eccv", "nlpcc", "generic",
];

fn next_paper_cache_seq() -> u64 {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

fn read_small_text_line(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_GIT_POINTER_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_GIT_POINTER_BYTES {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    Some(text.lines().next().unwrap_or("").trim().to_owned())
}

fn stamp_following_symlinks(path: &Path) -> Option<PaperFileStamp> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| PaperFileStamp::from_metadata(&meta))
}

fn resolve_git_dirs(canon_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let dot_git = canon_root.join(".git");
    let meta = std::fs::symlink_metadata(&dot_git).ok()?;
    let git_dir = if meta.file_type().is_dir() {
        dot_git
    } else if meta.file_type().is_file() {
        let line = read_small_text_line(&dot_git)?;
        let raw = line.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let candidate = PathBuf::from(raw);
        if candidate.is_absolute() {
            candidate
        } else {
            canon_root.join(candidate)
        }
    } else {
        return None;
    };
    let common_dir = match read_small_text_line(&git_dir.join("commondir")) {
        Some(raw) if !raw.is_empty() => {
            let candidate = PathBuf::from(&raw);
            if candidate.is_absolute() {
                candidate
            } else {
                git_dir.join(candidate)
            }
        }
        _ => git_dir.clone(),
    };
    Some((git_dir, common_dir))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitHeadIndexStamp {
    git_entry_stamp: PaperFileStamp,
    git_dir: Option<PathBuf>,
    head_stamp: Option<PaperFileStamp>,
    head_ref_name: Option<String>,
    head_ref_stamp: Option<PaperFileStamp>,
    common_head_ref_stamp: Option<PaperFileStamp>,
    packed_refs_stamp: Option<PaperFileStamp>,
    index_stamp: Option<PaperFileStamp>,
    gitignore_stamp: Option<PaperFileStamp>,
    info_exclude_stamp: Option<PaperFileStamp>,
}

fn capture_git_head_index_stamp(canon_root: &Path) -> Option<GitHeadIndexStamp> {
    let dot_git = canon_root.join(".git");
    let git_entry_stamp = PaperFileStamp::from_symlink_path(&dot_git)?;
    let Some((git_dir, common_dir)) = resolve_git_dirs(canon_root) else {
        return Some(GitHeadIndexStamp {
            git_entry_stamp,
            git_dir: None,
            head_stamp: None,
            head_ref_name: None,
            head_ref_stamp: None,
            common_head_ref_stamp: None,
            packed_refs_stamp: None,
            index_stamp: None,
            gitignore_stamp: stamp_following_symlinks(&canon_root.join(".gitignore")),
            info_exclude_stamp: None,
        });
    };
    let head_path = git_dir.join("HEAD");
    let head_stamp = stamp_following_symlinks(&head_path);
    let head_ref_name = read_small_text_line(&head_path)
        .and_then(|line| line.strip_prefix("ref:").map(|r| r.trim().to_owned()))
        .filter(|r| !r.is_empty());
    let (head_ref_stamp, common_head_ref_stamp) = match head_ref_name.as_deref() {
        Some(ref_name) => (
            stamp_following_symlinks(&git_dir.join(ref_name)),
            if common_dir != git_dir {
                stamp_following_symlinks(&common_dir.join(ref_name))
            } else {
                None
            },
        ),
        None => (None, None),
    };
    Some(GitHeadIndexStamp {
        git_entry_stamp,
        head_stamp,
        head_ref_name,
        head_ref_stamp,
        common_head_ref_stamp,
        packed_refs_stamp: stamp_following_symlinks(&common_dir.join("packed-refs")),
        index_stamp: stamp_following_symlinks(&git_dir.join("index")),
        gitignore_stamp: stamp_following_symlinks(&canon_root.join(".gitignore")),
        info_exclude_stamp: stamp_following_symlinks(&common_dir.join("info/exclude")),
        git_dir: Some(git_dir),
    })
}

#[cfg(test)]
static TEST_GIT_VALIDATION_RUNS: OnceLock<std::sync::Mutex<HashMap<PathBuf, u64>>> =
    OnceLock::new();

#[cfg(test)]
fn bump_test_git_validation(canon_root: &Path) {
    let mut guard = TEST_GIT_VALIDATION_RUNS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard.entry(canon_root.to_path_buf()).or_insert(0) += 1;
}

fn validate_git_untracked_digest(canon_root: &Path) -> Option<[u8; 32]> {
    #[cfg(test)]
    bump_test_git_validation(canon_root);
    git_untracked_files_digest(canon_root)
}

fn validate_git_status_digest(canon_root: &Path) -> Option<[u8; 32]> {
    #[cfg(test)]
    bump_test_git_validation(canon_root);
    git_tracked_status_digest(canon_root)
}

use super::retained_builds_digest::digest_retained_builds;

type PaperProjectSlotKey = (i64, String, PathBuf);

#[derive(Clone, Debug, PartialEq, Eq)]
struct PaperProjectFingerprint {
    owner_id: i64,
    tenant_id: String,
    canon_path: PathBuf,
    project_id: String,
    project_name: String,
    asset_url_prefix: String,
    git_head_and_index_stamp: Option<GitHeadIndexStamp>,
    sorted_matched_files_stat_digest: [u8; 32],
    watched_dirs_stat_digest: [u8; 32],
    nested_git_markers_digest: [u8; 32],
    skipped_dir_markers_digest: [u8; 32],
    untracked_files_digest: Option<[u8; 32]>,
    git_status_digest: Option<[u8; 32]>,
    retained_builds_digest: [u8; 32],
    primary_pdf_stamp: Option<PaperFileStamp>,
}

struct CachedPaperSnapshot<T> {
    fingerprint: PaperProjectFingerprint,
    manifest: ProjectWatchManifest,
    value: Arc<T>,
}

struct CachedPaperSlot<T> {
    snapshot: Arc<CachedPaperSnapshot<T>>,
    access_seq: AtomicU64,
}

fn paper_summary_cache(
) -> &'static RwLock<HashMap<PaperProjectSlotKey, CachedPaperSlot<Option<PaperProjectSummary>>>> {
    static CACHE: OnceLock<
        RwLock<HashMap<PaperProjectSlotKey, CachedPaperSlot<Option<PaperProjectSummary>>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn paper_overview_cache(
) -> &'static RwLock<HashMap<PaperProjectSlotKey, CachedPaperSlot<PaperProjectOverview>>> {
    static CACHE: OnceLock<
        RwLock<HashMap<PaperProjectSlotKey, CachedPaperSlot<PaperProjectOverview>>>,
    > = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

#[cfg(test)]
fn bump_test_counter(
    map: &'static OnceLock<std::sync::Mutex<HashMap<PaperProjectSlotKey, u64>>>,
    slot: &PaperProjectSlotKey,
) {
    let mut guard = map
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard.entry(slot.clone()).or_insert(0) += 1;
}

#[cfg(test)]
static TEST_SUMMARY_SCAN_RUNS: OnceLock<std::sync::Mutex<HashMap<PaperProjectSlotKey, u64>>> =
    OnceLock::new();

#[cfg(test)]
static TEST_OVERVIEW_SCAN_RUNS: OnceLock<std::sync::Mutex<HashMap<PaperProjectSlotKey, u64>>> =
    OnceLock::new();

#[cfg(test)]
static TEST_PDF_HASH_RUNS: OnceLock<std::sync::Mutex<HashMap<PaperTextHashSlotKey, u64>>> =
    OnceLock::new();

#[allow(clippy::too_many_arguments)]
fn snapshot_is_valid<T>(
    snapshot: &CachedPaperSnapshot<T>,
    owner_id: i64,
    tenant_id: &str,
    canon_path: &Path,
    project_id: &str,
    project_name: &str,
    asset_url_prefix: &str,
    retained_builds_digest: [u8; 32],
    include_git_status: bool,
) -> bool {
    let fp = &snapshot.fingerprint;
    if fp.owner_id != owner_id
        || fp.tenant_id != tenant_id
        || fp.canon_path != canon_path
        || fp.project_id != project_id
        || fp.project_name != project_name
        || fp.asset_url_prefix != asset_url_prefix
        || fp.retained_builds_digest != retained_builds_digest
    {
        return false;
    }
    if capture_git_head_index_stamp(canon_path) != fp.git_head_and_index_stamp {
        return false;
    }
    let current_primary_pdf_stamp = snapshot
        .manifest
        .primary_pdf
        .as_deref()
        .and_then(PaperFileStamp::from_symlink_path);
    if current_primary_pdf_stamp != fp.primary_pdf_stamp {
        return false;
    }
    if !watched_stamps_unchanged(&snapshot.manifest.watched_files)
        || !watched_stamps_unchanged(&snapshot.manifest.watched_dirs)
        || !watched_stamps_unchanged(&snapshot.manifest.nested_git_markers)
        || !watched_stamps_unchanged(&snapshot.manifest.skipped_dir_markers)
    {
        return false;
    }
    let check_untracked = snapshot.manifest.used_git;
    let check_status = include_git_status && snapshot.manifest.captured_git_snapshot;
    match (check_untracked, check_status) {
        (true, true) => std::thread::scope(|s| {
            let status_handle = s.spawn(|| validate_git_status_digest(canon_path));
            let untracked = validate_git_untracked_digest(canon_path);
            let status = status_handle.join().ok().flatten();
            untracked == fp.untracked_files_digest && status == fp.git_status_digest
        }),
        (true, false) => validate_git_untracked_digest(canon_path) == fp.untracked_files_digest,
        (false, true) => validate_git_status_digest(canon_path) == fp.git_status_digest,
        (false, false) => true,
    }
}

fn insert_paper_cache<T>(
    cache: &RwLock<HashMap<PaperProjectSlotKey, CachedPaperSlot<T>>>,
    slot_key: PaperProjectSlotKey,
    snapshot: Arc<CachedPaperSnapshot<T>>,
) {
    let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
    if !guard.contains_key(&slot_key) && guard.len() >= PAPER_PROJECT_CACHE_CAP {
        if let Some(evict_key) = guard
            .iter()
            .min_by_key(|(_, entry)| entry.access_seq.load(Ordering::Relaxed))
            .map(|(k, _)| k.clone())
        {
            guard.remove(&evict_key);
        }
    }
    guard.insert(
        slot_key,
        CachedPaperSlot {
            snapshot,
            access_seq: AtomicU64::new(next_paper_cache_seq()),
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn build_paper_fingerprint(
    owner_id: i64,
    tenant_id: String,
    input: &PaperOverviewInput,
    manifest: &ProjectWatchManifest,
    git_head_and_index_stamp: Option<GitHeadIndexStamp>,
    untracked_files_digest: Option<[u8; 32]>,
    git_status_digest: Option<[u8; 32]>,
    retained_builds_digest: [u8; 32],
) -> PaperProjectFingerprint {
    let primary_pdf_stamp = manifest.primary_pdf.as_ref().and_then(|pdf| {
        manifest
            .watched_files
            .binary_search_by(|(p, _)| p.cmp(pdf))
            .ok()
            .and_then(|idx| manifest.watched_files[idx].1)
            .or_else(|| PaperFileStamp::from_symlink_path(pdf))
    });
    PaperProjectFingerprint {
        owner_id,
        tenant_id,
        canon_path: input.project_path.clone(),
        project_id: input.project_id.clone(),
        project_name: input.project_name.clone(),
        asset_url_prefix: input.asset_url_prefix.clone(),
        git_head_and_index_stamp,
        sorted_matched_files_stat_digest: digest_watched_stamps(&manifest.watched_files),
        watched_dirs_stat_digest: digest_watched_stamps(&manifest.watched_dirs),
        nested_git_markers_digest: digest_watched_stamps(&manifest.nested_git_markers),
        skipped_dir_markers_digest: digest_watched_stamps(&manifest.skipped_dir_markers),
        untracked_files_digest: manifest
            .used_git
            .then_some(untracked_files_digest)
            .flatten(),
        git_status_digest: manifest
            .captured_git_snapshot
            .then_some(git_status_digest)
            .flatten(),
        retained_builds_digest,
        primary_pdf_stamp,
    }
}

fn load_or_analyze_paper_summary_sync(
    owner_id: i64,
    tenant_id: String,
    input: PaperOverviewInput,
) -> Arc<Option<PaperProjectSummary>> {
    let retained_digest = digest_retained_builds(&input.retained_builds);
    let slot_key = (owner_id, tenant_id.clone(), input.project_path.clone());
    let candidate = {
        let guard = paper_summary_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&slot_key).map(|slot| {
            slot.access_seq
                .store(next_paper_cache_seq(), Ordering::Relaxed);
            Arc::clone(&slot.snapshot)
        })
    };
    if let Some(snapshot) = candidate {
        if snapshot_is_valid(
            &snapshot,
            owner_id,
            &tenant_id,
            &input.project_path,
            &input.project_id,
            &input.project_name,
            &input.asset_url_prefix,
            retained_digest,
            false,
        ) {
            return Arc::clone(&snapshot.value);
        }
    }
    #[cfg(test)]
    bump_test_counter(&TEST_SUMMARY_SCAN_RUNS, &slot_key);
    // Capture git metadata before scanning so concurrent edits trigger a miss next time;
    // reuse `manifest.untracked_files_digest` instead of spawning a duplicate pre-scan git call.
    let git_stamp = capture_git_head_index_stamp(&input.project_path);
    let (summary, manifest) = analyze_paper_project_summary_with_manifest(&input);
    let fingerprint = build_paper_fingerprint(
        owner_id,
        tenant_id,
        &input,
        &manifest,
        git_stamp,
        manifest.untracked_files_digest,
        None,
        retained_digest,
    );
    let value = Arc::new(summary);
    insert_paper_cache(
        paper_summary_cache(),
        slot_key,
        Arc::new(CachedPaperSnapshot {
            fingerprint,
            manifest,
            value: Arc::clone(&value),
        }),
    );
    value
}

pub(super) fn load_or_analyze_paper_overview_sync(
    owner_id: i64,
    tenant_id: String,
    input: PaperOverviewInput,
) -> Arc<PaperProjectOverview> {
    load_or_analyze_paper_overview_with_git_status_sync(owner_id, tenant_id, input, true)
}

/// Variant for endpoints (such as `GET /api/v4/paper/campaigns`) that only
/// project manuscript readiness/artifacts and never read `git_status`, avoiding
/// redundant per-project `git status` subprocesses during cache validation.
pub(super) fn load_or_analyze_paper_overview_without_git_status_sync(
    owner_id: i64,
    tenant_id: String,
    input: PaperOverviewInput,
) -> Arc<PaperProjectOverview> {
    load_or_analyze_paper_overview_with_git_status_sync(owner_id, tenant_id, input, false)
}

fn load_or_analyze_paper_overview_with_git_status_sync(
    owner_id: i64,
    tenant_id: String,
    input: PaperOverviewInput,
    include_git_status: bool,
) -> Arc<PaperProjectOverview> {
    let retained_digest = digest_retained_builds(&input.retained_builds);
    let slot_key = (owner_id, tenant_id.clone(), input.project_path.clone());
    let candidate = {
        let guard = paper_overview_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(&slot_key).map(|slot| {
            slot.access_seq
                .store(next_paper_cache_seq(), Ordering::Relaxed);
            Arc::clone(&slot.snapshot)
        })
    };
    if let Some(snapshot) = candidate {
        if snapshot_is_valid(
            &snapshot,
            owner_id,
            &tenant_id,
            &input.project_path,
            &input.project_id,
            &input.project_name,
            &input.asset_url_prefix,
            retained_digest,
            include_git_status,
        ) {
            return Arc::clone(&snapshot.value);
        }
    }
    #[cfg(test)]
    bump_test_counter(&TEST_OVERVIEW_SCAN_RUNS, &slot_key);
    let git_stamp = capture_git_head_index_stamp(&input.project_path);
    let (overview, manifest) = analyze_paper_project_with_manifest(&input);
    let fingerprint = build_paper_fingerprint(
        owner_id,
        tenant_id,
        &input,
        &manifest,
        git_stamp,
        manifest.untracked_files_digest,
        manifest.git_status_digest,
        retained_digest,
    );
    let value = Arc::new(overview);
    insert_paper_cache(
        paper_overview_cache(),
        slot_key,
        Arc::new(CachedPaperSnapshot {
            fingerprint,
            manifest,
            value: Arc::clone(&value),
        }),
    );
    value
}

type PaperTextHashSlotKey = (i64, String, PathBuf, PathBuf);

struct CachedPaperTextHash {
    stamp: PaperFileStamp,
    hash: Option<String>,
    access_seq: AtomicU64,
}

fn paper_text_hash_cache() -> &'static RwLock<HashMap<PaperTextHashSlotKey, CachedPaperTextHash>> {
    static CACHE: OnceLock<RwLock<HashMap<PaperTextHashSlotKey, CachedPaperTextHash>>> =
        OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(HashMap::new()))
}

fn regular_pdf_stamp_under_root(canon_root: &Path, pdf_path: &Path) -> Option<PaperFileStamp> {
    let rel = pdf_path.strip_prefix(canon_root).ok()?;
    let mut cursor = canon_root.to_path_buf();
    let mut last_meta: Option<std::fs::Metadata> = None;
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cursor.push(seg);
                let meta = std::fs::symlink_metadata(&cursor).ok()?;
                if meta.file_type().is_symlink() {
                    return None;
                }
                last_meta = Some(meta);
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    let meta = last_meta?;
    meta.file_type()
        .is_file()
        .then(|| PaperFileStamp::from_metadata(&meta))
}

fn cached_pdf_paper_text_hash_sync(
    owner_id: i64,
    tenant_id: String,
    canon_root: &Path,
    pdf_path: &Path,
) -> Option<String> {
    let slot_key = (
        owner_id,
        tenant_id,
        canon_root.to_path_buf(),
        pdf_path.to_path_buf(),
    );
    let stamp = regular_pdf_stamp_under_root(canon_root, pdf_path);
    if let Some(current_stamp) = stamp {
        let guard = paper_text_hash_cache()
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get(&slot_key) {
            if entry.stamp == current_stamp {
                entry
                    .access_seq
                    .store(next_paper_cache_seq(), Ordering::Relaxed);
                return entry.hash.clone();
            }
        }
    }
    #[cfg(test)]
    {
        let mut guard = TEST_PDF_HASH_RUNS
            .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard.entry(slot_key.clone()).or_insert(0) += 1;
    }
    let bytes = read_paper_source_bytes(
        canon_root,
        pdf_path,
        Some(crate::routes::paper_pipeline::MAX_PDF_DOWNLOAD_BYTES),
    )
    .ok()?;
    let computed =
        tofu_paper::pdf_text::extract_manuscript_text(&bytes).map(|text| paper_text_hash(&text));
    if let Some(current_stamp) = stamp {
        let mut guard = paper_text_hash_cache()
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if !guard.contains_key(&slot_key) && guard.len() >= PAPER_TEXT_HASH_CACHE_CAP {
            if let Some(evict_key) = guard
                .iter()
                .min_by_key(|(_, entry)| entry.access_seq.load(Ordering::Relaxed))
                .map(|(k, _)| k.clone())
            {
                guard.remove(&evict_key);
            }
        }
        guard.insert(
            slot_key,
            CachedPaperTextHash {
                stamp: current_stamp,
                hash: computed.clone(),
                access_seq: AtomicU64::new(next_paper_cache_seq()),
            },
        );
    }
    computed
}

#[derive(Clone, Debug)]
pub(super) struct OwnedProject {
    pub(super) id: String,
    pub(super) asset_token: String,
    pub(super) canon_path: PathBuf,
    pub(super) display_path: String,
    pub(super) name: String,
    pub(super) lead_conversation_id: Option<String>,
    pub(super) lead_name: Option<String>,
}

fn project_display_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("project")
        .to_owned()
}

fn decode_project_id_as_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PROJECT_ID_CHARS {
        return None;
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') {
        return Some(trimmed.to_owned());
    }
    // Support URL-safe base64-encoded project paths (`URL_SAFE_NO_PAD` or `URL_SAFE`).
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let clean = text.trim();
    if clean.starts_with('/') || clean.starts_with('~') {
        Some(clean.to_owned())
    } else {
        None
    }
}

const OWNED_CHILD_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".tofu",
    "node_modules",
    "__pycache__",
    "venv",
    ".venv",
    "vendor",
    "vendors",
    "dist",
    "target",
    "texmf",
    "site-packages",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
    ".nuxt",
    "data",
    "worktrees",
    "shadow-checkpoints",
    "backups",
    "logs",
    "uploads",
];

fn is_internal_ephemeral_project_path(norm_path: &str) -> bool {
    let lower = norm_path.to_ascii_lowercase();
    lower.ends_with("/.tofu-watchdog")
        || lower.contains("/.tofu-watchdog/")
        || lower.ends_with("/data/router")
        || lower.contains("/data/router/")
        || lower.ends_with("/data/router-home")
        || lower.contains("/data/router-home/")
        || lower.ends_with("/.tofu-worktrees")
        || lower.contains("/.tofu-worktrees/")
        || lower.ends_with("/data/worktrees")
        || lower.contains("/data/worktrees/")
        || lower.contains("/data/shadow-checkpoints/")
        || lower.contains("/data/releases/")
        || lower.contains("/.tofu/worktrees/")
}

/// True iff `parent`'s paper scanner (`tofu-paper::project_overview`) walks into `child`
/// (i.e. `child` is strictly inside `parent` and no `.git`, dot-directory, or
/// `SOURCE_SKIP_DIRS` boundary sits between them).
fn parent_scanner_covers_child(parent: &Path, child: &Path) -> bool {
    if parent == child {
        return false;
    }
    let Ok(rel) = child.strip_prefix(parent) else {
        return false;
    };
    let mut cursor = parent.to_path_buf();
    for comp in rel.components() {
        let Component::Normal(seg) = comp else {
            return false;
        };
        let name = seg.to_string_lossy();
        let lower = name.to_ascii_lowercase();
        if name.starts_with('.') || OWNED_CHILD_SKIP_DIRS.contains(&lower.as_str()) {
            return false;
        }
        cursor.push(seg);
        if std::fs::symlink_metadata(cursor.join(".git")).is_ok() {
            return false;
        }
    }
    true
}

#[derive(Clone, Debug, Default)]
pub(super) struct OwnedProjectSources {
    pub(super) raw_paths: Vec<String>,
    pub(super) lead_by_norm_path: HashMap<String, (String, Option<String>)>,
}

fn push_candidate_path(raw: &str, seen: &mut HashSet<String>, out: &mut Vec<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    let norm = normalize_project_path(trimmed);
    if norm.is_empty() || is_internal_ephemeral_project_path(&norm) {
        return;
    }
    if seen.insert(norm) {
        out.push(trimmed.to_owned());
    }
}

pub(super) async fn collect_owned_project_sources(
    routes: &NativeRoutes,
    owner_id: i64,
) -> OwnedProjectSources {
    let mut raw_paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut lead_by_norm_path: HashMap<String, (String, Option<String>)> = HashMap::new();

    // 1. Recent projects, first page of coordination bindings, owned folder presets,
    //    and first page of owned conversations fetched concurrently.
    let mut recent_q = Map::new();
    recent_q.insert("user_id".to_owned(), Value::from(owner_id));
    let mut first_conv_q = Map::new();
    first_conv_q.insert("user_id".to_owned(), Value::from(owner_id));
    first_conv_q.insert("catalog_page".to_owned(), Value::Bool(true));
    first_conv_q.insert("include_messages".to_owned(), Value::Bool(false));
    first_conv_q.insert(
        "order_by".to_owned(),
        Value::String("updated_at_desc".to_owned()),
    );
    first_conv_q.insert("limit".to_owned(), Value::from(1000i64));
    first_conv_q.insert("exclude_workers".to_owned(), Value::Bool(true));
    first_conv_q.insert(
        "settings_keys".to_owned(),
        json!(["projectPath", "projectPaths"]),
    );

    let (recent_res, first_bindings_res, folders_res, first_convs_res) = tokio::join!(
        routes.query("project.recent.list", recent_q),
        router::coordination_binding_page_with_limit(
            routes,
            owner_id,
            "",
            router::RECORD_LIST_PROTOCOL_MAX_PAGE,
        ),
        folders::list_owned_folders(routes, owner_id),
        routes.query("conversation.list", first_conv_q),
    );

    if let Ok(Value::Array(items)) = recent_res {
        for item in items {
            if let Some(p) = item.get("path").and_then(Value::as_str) {
                push_candidate_path(p, &mut seen, &mut raw_paths);
            }
        }
    }

    // 2. Owned coordination bindings (projects visible in `#/world` & Coordinator).
    let mut after_key = String::new();
    let mut next_page = Some(first_bindings_res);
    loop {
        let page_res = match next_page.take() {
            Some(first) => first,
            None => {
                router::coordination_binding_page_with_limit(
                    routes,
                    owner_id,
                    &after_key,
                    router::RECORD_LIST_PROTOCOL_MAX_PAGE,
                )
                .await
            }
        };
        let Ok(rows) = page_res else {
            break;
        };
        let count = rows.len();
        let last_key = rows
            .last()
            .and_then(|row| row.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for row in &rows {
            if let Some(val) = row.get("value").and_then(Value::as_object) {
                if let Some(p) = val.get("projectPath").and_then(Value::as_str) {
                    let norm = normalize_project_path(p.trim());
                    if !norm.is_empty() && !is_internal_ephemeral_project_path(&norm) {
                        if let Some(conv_id) = val
                            .get("conversationId")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            let label = val
                                .get("displayName")
                                .or_else(|| val.get("name"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            lead_by_norm_path
                                .entry(norm)
                                .or_insert_with(|| (conv_id.to_owned(), label));
                        }
                    }
                    push_candidate_path(p, &mut seen, &mut raw_paths);
                }
            }
        }
        if count < router::RECORD_LIST_PROTOCOL_MAX_PAGE
            || last_key.is_empty()
            || last_key == after_key
        {
            break;
        }
        after_key = last_key;
    }

    // 3. Owned folder presets (`folders.json`).
    if let Ok(folder_rows) = folders_res {
        for folder in folder_rows {
            if let Some(paths) = folder.get("projectPaths").and_then(Value::as_array) {
                for p in paths.iter().filter_map(Value::as_str) {
                    push_candidate_path(p, &mut seen, &mut raw_paths);
                }
            }
            if let Some(p) = folder.get("projectPath").and_then(Value::as_str) {
                push_candidate_path(p, &mut seen, &mut raw_paths);
            }
        }
    }

    // 4. Owned conversations' workspace roots (covers projects created via `tofu conv create`
    //    or direct chats before any UI recent-touch or Coordinator binding exists).
    let mut next_convs = Some(first_convs_res);
    let mut before_updated_at: Option<i64> = None;
    let mut before_id = String::new();
    loop {
        let page_res = match next_convs.take() {
            Some(first) => first,
            None => {
                let mut conv_q = Map::new();
                conv_q.insert("user_id".to_owned(), Value::from(owner_id));
                conv_q.insert("catalog_page".to_owned(), Value::Bool(true));
                conv_q.insert("include_messages".to_owned(), Value::Bool(false));
                conv_q.insert(
                    "order_by".to_owned(),
                    Value::String("updated_at_desc".to_owned()),
                );
                conv_q.insert("limit".to_owned(), Value::from(1000i64));
                conv_q.insert("exclude_workers".to_owned(), Value::Bool(true));
                conv_q.insert(
                    "settings_keys".to_owned(),
                    json!(["projectPath", "projectPaths"]),
                );
                if let Some(ts) = before_updated_at {
                    conv_q.insert("before_updated_at".to_owned(), Value::from(ts));
                }
                if !before_id.is_empty() {
                    conv_q.insert("before_id".to_owned(), Value::String(before_id.clone()));
                }
                routes.query("conversation.list", conv_q).await
            }
        };
        let Ok(Value::Object(obj)) = page_res else {
            break;
        };
        let Some(items) = obj.get("items").and_then(Value::as_array) else {
            break;
        };
        for doc in items {
            let meta = doc.get("metadata").unwrap_or(doc);
            let settings = meta.get("settings");
            if let Some(p) = settings
                .and_then(|s| s.get("projectPath"))
                .and_then(Value::as_str)
            {
                push_candidate_path(p, &mut seen, &mut raw_paths);
            }
            if let Some(arr) = settings
                .and_then(|s| s.get("projectPaths"))
                .and_then(Value::as_array)
            {
                for p in arr.iter().filter_map(Value::as_str) {
                    push_candidate_path(p, &mut seen, &mut raw_paths);
                }
            }
        }
        let has_more = obj
            .get("has_more")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !has_more || items.is_empty() {
            break;
        }
        let last_meta = items.last().map(|doc| doc.get("metadata").unwrap_or(doc));
        let next_ts = last_meta
            .and_then(|m| m.get("updated_at").or_else(|| m.get("updatedAt")))
            .and_then(Value::as_i64);
        let next_id = last_meta
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if next_ts.is_none()
            || next_id.is_empty()
            || (next_ts == before_updated_at && next_id == before_id)
        {
            break;
        }
        before_updated_at = next_ts;
        before_id = next_id;
    }

    OwnedProjectSources {
        raw_paths,
        lead_by_norm_path,
    }
}

async fn collect_owned_project_paths(routes: &NativeRoutes, owner_id: i64) -> Vec<String> {
    collect_owned_project_sources(routes, owner_id)
        .await
        .raw_paths
}

pub(super) async fn resolve_owned_projects(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Vec<OwnedProject> {
    let sources = collect_owned_project_sources(routes, owner_id).await;
    let raw_paths = sources.raw_paths;
    let lead_by_norm = sources.lead_by_norm_path;
    crate::spawn_blocking(move || {
        let mut canonical: Vec<(PathBuf, Option<(String, Option<String>)>)> = Vec::new();
        let mut seen_canon: HashSet<PathBuf> = HashSet::new();
        for raw in raw_paths {
            let Ok(canon) = paper_root_dir(&raw) else {
                continue;
            };
            if !seen_canon.insert(canon.clone()) {
                continue;
            }
            let norm_raw = normalize_project_path(raw.trim());
            let norm_canon = normalize_project_path(&canon.to_string_lossy());
            let lead = lead_by_norm
                .get(&norm_canon)
                .or_else(|| lead_by_norm.get(&norm_raw))
                .cloned();
            canonical.push((canon, lead));
        }
        // Sort parent directories ahead of nested child directories so a parent
        // repo that already scans its non-git subdirectories absorbs child
        // conversation paths (e.g. `acl2027-papers` absorbs `acl2027-papers/acl3_*`)
        // without double-reporting manuscripts.
        canonical.sort_by_key(|(p, _)| (p.components().count(), p.clone()));
        let mut kept: Vec<(PathBuf, Option<(String, Option<String>)>)> =
            Vec::with_capacity(canonical.len());
        for (canon, lead) in canonical {
            let covered_by_parent = kept
                .iter()
                .any(|(parent, _)| parent_scanner_covers_child(parent, &canon));
            if covered_by_parent {
                continue;
            }
            kept.push((canon, lead));
        }
        kept.into_iter()
            .map(|(canon, lead)| {
                let display_path = canon.to_string_lossy().into_owned();
                let norm = normalize_project_path(&display_path);
                let id = stable_project_id(&norm);
                let name = project_display_name(&canon);
                let (lead_conversation_id, lead_name) = match lead {
                    Some((cid, lname)) => (Some(cid), lname.or_else(|| Some(name.clone()))),
                    None => (None, None),
                };
                OwnedProject {
                    asset_token: id.clone(),
                    id,
                    canon_path: canon,
                    display_path,
                    name,
                    lead_conversation_id,
                    lead_name,
                }
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

fn owned_project_from_canon(canon: PathBuf, is_owned: bool) -> OwnedProject {
    let display_path = canon.to_string_lossy().into_owned();
    let norm = normalize_project_path(&display_path);
    let id = stable_project_id(&norm);
    let asset_token = if is_owned {
        id.clone()
    } else {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&display_path)
    };
    OwnedProject {
        id,
        asset_token,
        name: project_display_name(&canon),
        canon_path: canon,
        display_path,
        lead_conversation_id: None,
        lead_name: None,
    }
}

pub(super) async fn resolve_authorized_project(
    routes: &NativeRoutes,
    owner_id: i64,
    project_id_param: &str,
    query_path: Option<&str>,
    method: &Method,
    req_path: &str,
    request_id: &str,
) -> Result<OwnedProject, Response<BoxBody>> {
    let raw_paths = collect_owned_project_paths(routes, owner_id).await;

    // 1. Direct lexical match against owned project stable ID (canonicalizes only the match).
    let trimmed_id = project_id_param.trim();
    let wants_id_lookup =
        !trimmed_id.is_empty() && trimmed_id != "by-path" && trimmed_id != "active";
    if wants_id_lookup {
        if let Some(raw_match) = raw_paths
            .iter()
            .find(|p| stable_project_id(&normalize_project_path(p)) == trimmed_id)
            .cloned()
        {
            let target_id = trimmed_id.to_owned();
            if let Ok(Ok(canon)) = crate::spawn_blocking(move || paper_root_dir(&raw_match)).await {
                let candidate = owned_project_from_canon(canon, true);
                if candidate.id == target_id {
                    return Ok(candidate);
                }
            }
        }
    }

    // 2. Explicit `?path=...` query or decoded `{project_id}` path.
    let decoded_id_path = decode_project_id_as_path(trimmed_id);
    let candidate_raw = query_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| decoded_id_path.clone());

    let Some(raw) = candidate_raw else {
        // Fallback: resolve unnormalized owned paths (e.g. `~` or `..`) only when no
        // lexical ID match and no explicit path were supplied.
        if wants_id_lookup && !raw_paths.is_empty() {
            let target_id = trimmed_id.to_owned();
            let found = crate::spawn_blocking(move || {
                for p in raw_paths {
                    if let Ok(canon) = paper_root_dir(&p) {
                        let proj = owned_project_from_canon(canon, true);
                        if proj.id == target_id {
                            return Some(proj);
                        }
                    }
                }
                None
            })
            .await
            .unwrap_or(None);
            if let Some(proj) = found {
                return Ok(proj);
            }
        }
        return Err(v4_not_found(
            method,
            "Project not found",
            req_path,
            request_id,
        ));
    };

    if raw.chars().count() > MAX_PROJECT_ID_CHARS {
        return Err(v4_bad_request(
            method,
            "Project path exceeds maximum length",
            req_path,
            request_id,
        ));
    }

    let raw_clone = raw.clone();
    let resolved = crate::spawn_blocking(move || paper_root_dir(&raw_clone))
        .await
        .map_err(|_| {
            v4_internal_error(method, "Project resolution failed", req_path, request_id)
        })?;

    let canon = match resolved {
        Ok(dir) => dir,
        Err(err) => {
            // Preserve step-1 precedence when a stable ID matched an unnormalized owned path.
            if wants_id_lookup && decoded_id_path.is_none() && !raw_paths.is_empty() {
                let target_id = trimmed_id.to_owned();
                if let Ok(Some(proj)) = crate::spawn_blocking(move || {
                    for p in raw_paths {
                        if let Ok(c) = paper_root_dir(&p) {
                            let proj = owned_project_from_canon(c, true);
                            if proj.id == target_id {
                                return Some(proj);
                            }
                        }
                    }
                    None
                })
                .await
                {
                    return Ok(proj);
                }
            }
            return Err(v4_not_found(method, &err.message, req_path, request_id));
        }
    };

    let display_path = canon.to_string_lossy().into_owned();
    let norm = normalize_project_path(&display_path);
    let canon_id = stable_project_id(&norm);
    let check_unnormalized_id =
        wants_id_lookup && decoded_id_path.is_none() && canon_id != trimmed_id;
    let lexically_owned = raw_paths.iter().any(|p| normalize_project_path(p) == norm);
    if lexically_owned && !check_unnormalized_id {
        return Ok(owned_project_from_canon(canon, true));
    }

    if !raw_paths.is_empty() && (!lexically_owned || check_unnormalized_id) {
        let target_id = check_unnormalized_id.then(|| trimmed_id.to_owned());
        let target_canon = canon.clone();
        let matched = crate::spawn_blocking(move || {
            let mut path_match: Option<OwnedProject> = None;
            for p in raw_paths {
                let Ok(c) = paper_root_dir(&p) else {
                    continue;
                };
                if let Some(ref tid) = target_id {
                    let proj = owned_project_from_canon(c.clone(), true);
                    if proj.id == *tid {
                        return Some(proj);
                    }
                }
                if path_match.is_none() && c == target_canon {
                    path_match = Some(owned_project_from_canon(c, true));
                    if target_id.is_none() {
                        return path_match;
                    }
                }
            }
            path_match
        })
        .await
        .unwrap_or(None);
        if let Some(proj) = matched {
            return Ok(proj);
        }
    }

    // Enterprise seam (`AGENTS.md` Principle 1): multi-user deployments require
    // explicit project ownership membership; personal local mode validates the
    // regular local directory via `paper_root_dir` (refusing symlinks).
    // TODO(enterprise): require registered project membership in multi-tenant mode.
    if !is_personal_deployment() {
        return Err(v4_forbidden(
            method,
            "Project is not registered for this owner",
            req_path,
            request_id,
        ));
    }

    Ok(owned_project_from_canon(canon, false))
}

pub(super) async fn collect_retained_build_hints(
    routes: &NativeRoutes,
    owner_id: i64,
    project_path: &str,
) -> Vec<RetainedBuildHint> {
    let Some(coord_conv_id) =
        projects::coordinator_conversation_id(routes, owner_id, project_path).await
    else {
        return Vec::new();
    };
    let mut q = Map::new();
    q.insert("user_id".to_owned(), Value::from(owner_id));
    q.insert("conversation_id".to_owned(), Value::String(coord_conv_id));
    let Ok(Value::Object(proj)) = routes.query("paper.document.current", q).await else {
        return Vec::new();
    };
    retained_build_hints_from_current(&proj)
}

/// Project the `paper.document.current` storage record onto the immutable build
/// hint consumed by the overview scanner. The storage document status is
/// `idle|pending|ready|failed|interrupted`; the retained receipt itself owns
/// the build outcome (`success|failed|cancelled`), `completed_at`, and
/// `document.pdf` artifact.
fn retained_build_hints_from_current(proj: &Map<String, Value>) -> Vec<RetainedBuildHint> {
    let source = proj
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let main_file = source
        .get("main_file")
        .and_then(Value::as_str)
        .or_else(|| source.get("path").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    if main_file.is_empty() {
        return Vec::new();
    }
    let document_id = proj
        .get("document_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let receipt = proj.get("receipt").and_then(Value::as_object);
    let status = receipt
        .and_then(|r| r.get("status"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            match proj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
            {
                "pending" => "building",
                "ready" => "success",
                "failed" | "interrupted" => "failed",
                other => other,
            }
            .to_owned()
        });
    let build_id = receipt
        .and_then(|r| r.get("build_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let compiled_at_ms = receipt
        .and_then(|r| {
            r.get("completed_at")
                .or_else(|| r.get("finished_at_ms"))
                .or_else(|| r.get("created_at_ms"))
        })
        .and_then(Value::as_i64);
    let page_count = receipt
        .and_then(|r| r.get("page_count"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    let has_pdf = receipt
        .and_then(|r| r.get("artifacts"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .any(|a| a.get("name").and_then(Value::as_str) == Some("document.pdf"))
        });
    let pdf_url = if has_pdf && !document_id.is_empty() && !build_id.is_empty() {
        Some(format!(
            "/api/v4/paper/builds/{}/{}/artifacts/document.pdf",
            percent_encode_component(&document_id),
            percent_encode_component(&build_id),
        ))
    } else {
        None
    };
    let error_messages = receipt
        .and_then(|r| r.get("diagnostics"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|d| d.get("severity").and_then(Value::as_str) == Some("error"))
                .filter_map(|d| d.get("message").and_then(Value::as_str))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    vec![RetainedBuildHint {
        main_file,
        document_id,
        build_id,
        status,
        pdf_url,
        compiled_at_ms,
        page_count,
        error_messages,
    }]
}

/// Mirror `frontend/src/features/paper/library.ts` (`bindProjectManuscript`):
/// known `REVIEW_VENUES` match case-insensitively, any other non-empty venue
/// label maps to `"generic"`, and unset/blank hints stay `None` (query all).
fn normalize_review_venue(target: Option<&str>) -> Option<&'static str> {
    let raw = target?.trim();
    if raw.is_empty() {
        return None;
    }
    REVIEW_VENUES
        .iter()
        .copied()
        .find(|venue| venue.eq_ignore_ascii_case(raw))
        .or(Some("generic"))
}

async fn lookup_cached_reviews(
    routes: &NativeRoutes,
    owner_id: i64,
    papers: &[(usize, String, Option<String>)],
) -> HashMap<usize, CachedReviewHint> {
    let mut keys = Vec::new();
    let mut payloads = Vec::new();
    for (index, hash, target) in papers {
        let normalized = normalize_review_venue(target.as_deref());
        for venue in REVIEW_VENUES {
            if normalized.is_some_and(|v| v != venue) {
                continue;
            }
            for language in ["en", "zh"] {
                let mut q = Map::new();
                q.insert("user_id".into(), Value::from(owner_id));
                q.insert("paper_hash".into(), Value::String(hash.clone()));
                q.insert(
                    "lang".into(),
                    Value::String(format!("review:{venue}:{language}")),
                );
                keys.push((*index, venue));
                payloads.push(q);
            }
        }
    }
    let mut reviews = HashMap::new();
    if payloads.is_empty() {
        return reviews;
    }
    if let Ok(results) = routes.query_many("paper.report.get", payloads).await {
        for ((index, venue), row) in keys.into_iter().zip(results) {
            if let Some(body) = row
                .get("content")
                .or_else(|| row.get("report"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                reviews.entry(index).or_insert_with(|| CachedReviewHint {
                    venue: Some(venue.to_ascii_uppercase()),
                    review_body: body.to_owned(),
                });
            }
        }
    }
    reviews
}

/// Re-resolve the authorized manuscript at start. Never use caller-provided
/// file paths, title, synopsis or alternate text as the source of a project review.
pub(in crate::routes) async fn project_review_source(
    routes: &NativeRoutes,
    principal: &AuthContext,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<String, Response<BoxBody>> {
    let principal = Some(principal);
    let Some(owner_id) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !paper_document_tenant_matches(routes, principal) {
        return Err(v4_not_found(method, "Project not found", path, request_id));
    }
    let field = |key: &str| obj.get(key).and_then(Value::as_str).unwrap_or_default();
    let id = field("project_id");
    let manuscript = field("manuscript_id").to_owned();
    let expected = field("paper_hash").to_owned();
    if id.is_empty() || manuscript.is_empty() || expected.is_empty() {
        return Err(v4_bad_request(
            method,
            "Project, manuscript and PDF hash are required",
            path,
            request_id,
        ));
    }
    let project = resolve_authorized_project(
        routes,
        owner_id,
        id,
        obj.get("project_path").and_then(Value::as_str),
        method,
        path,
        request_id,
    )
    .await?;
    if project.id != id {
        return Err(v4_not_found(method, "Project not found", path, request_id));
    }
    let input = PaperOverviewInput {
        asset_url_prefix: asset_url_prefix_for(&project),
        retained_builds: collect_retained_build_hints(routes, owner_id, &project.display_path)
            .await,
        project_id: project.id,
        project_path: project.canon_path.clone(),
        project_name: project.name,
        cached_review: None,
        now_ms: now_millis(),
    };
    let tenant = tenant_id_str(principal);
    crate::spawn_blocking(move || {
        let overview = load_or_analyze_paper_overview_sync(owner_id, tenant, input);
        let ms = overview
            .manuscripts
            .iter()
            .find(|ms| ms.id == manuscript && !ms.pdf_is_stale)?;
        let pdf = project.canon_path.join(ms.pdf_rel_path.as_deref()?);
        let bytes = read_paper_source_bytes(
            &project.canon_path,
            &pdf,
            Some(crate::routes::paper_pipeline::MAX_PDF_DOWNLOAD_BYTES),
        )
        .ok()?;
        let text = tofu_paper::pdf_text::extract_manuscript_text(&bytes)?;
        (!text.trim().is_empty() && paper_text_hash(&text) == expected).then_some(text)
    })
    .await
    .map_err(|_| v4_internal_error(method, "Failed to read manuscript", path, request_id))?
    .ok_or_else(|| {
        v4_bad_request(
            method,
            "Manuscript changed or unreadable. Recompile and refresh the project.",
            path,
            request_id,
        )
    })
}

pub(super) fn asset_url_prefix_for(project: &OwnedProject) -> String {
    let encoded_proj = percent_encode_component(&project.asset_token);
    format!("/api/v4/paper/project-asset?project={encoded_proj}&file=")
}

pub(super) async fn handle_project_paper_overview(
    routes: &NativeRoutes,
    project_id_param: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Project not found", path, request_id);
    }

    let query_path = query_param(query, "path");
    let project = match resolve_authorized_project(
        routes,
        owner_id,
        project_id_param,
        query_path.as_deref(),
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let tenant_id = tenant_id_str(principal);
    let retained_builds =
        collect_retained_build_hints(routes, owner_id, &project.display_path).await;
    let now_ms = now_millis();
    let asset_url_prefix = asset_url_prefix_for(&project);

    let input = PaperOverviewInput {
        project_id: project.id.clone(),
        project_path: project.canon_path.clone(),
        project_name: project.name.clone(),
        asset_url_prefix,
        retained_builds,
        cached_review: None,
        now_ms,
    };

    let tenant_for_task = tenant_id.clone();
    let first_pass = match crate::spawn_blocking(move || {
        load_or_analyze_paper_overview_sync(owner_id, tenant_for_task, input)
    })
    .await
    {
        Ok(ov) => ov,
        Err(_) => {
            return v4_internal_error(method, "Paper project analysis failed", path, request_id);
        }
    };

    // Hash each current manuscript off the async executor, then batch all
    // report lookups. Keep owner-specific projections out of the shared scan.
    let pdfs: Vec<_> = first_pass
        .manuscripts
        .iter()
        .enumerate()
        .filter_map(|(index, ms)| {
            if ms.pdf_is_stale {
                return None;
            }
            Some((
                index,
                project.canon_path.join(ms.pdf_rel_path.as_deref()?),
                ms.venue_hint.clone(),
            ))
        })
        .collect();
    let root = project.canon_path.clone();
    let papers = crate::spawn_blocking(move || {
        pdfs.into_iter()
            .filter_map(|(index, pdf, venue)| {
                let hash =
                    cached_pdf_paper_text_hash_sync(owner_id, tenant_id.clone(), &root, &pdf)?;
                Some((index, hash, venue))
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let reviews = lookup_cached_reviews(routes, owner_id, &papers).await;
    let mut overview = first_pass;
    for (index, hash, _) in papers {
        let ms = &mut Arc::make_mut(&mut overview).manuscripts[index];
        ms.check_health.paper_hash = Some(hash);
        if let Some(review) = reviews.get(&index) {
            apply_manuscript_review(ms, review);
        }
    }
    let overview_ref = overview.as_ref();
    let Ok(payload) = serde_json::to_value(overview_ref) else {
        return v4_internal_error(
            method,
            "Failed to serialize paper overview",
            path,
            request_id,
        );
    };
    v4_conditional_read_response(method, headers, &payload, request_id)
}

pub(super) async fn handle_paper_projects_list(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_conditional_read_response(
            method,
            headers,
            &json!({ "projects": [] }),
            request_id,
        );
    }

    let tenant_id = tenant_id_str(principal);
    let owned = resolve_owned_projects(routes, owner_id).await;
    let now_ms = now_millis();

    let retained = futures_util::future::join_all(
        owned
            .iter()
            .map(|project| collect_retained_build_hints(routes, owner_id, &project.display_path)),
    )
    .await;

    let scan_tasks = owned
        .into_iter()
        .zip(retained)
        .map(|(project, retained_builds)| {
            let tenant_for_task = tenant_id.clone();
            let input = PaperOverviewInput {
                project_id: project.id.clone(),
                project_path: project.canon_path.clone(),
                project_name: project.name.clone(),
                asset_url_prefix: asset_url_prefix_for(&project),
                retained_builds,
                cached_review: None,
                now_ms,
            };
            crate::spawn_blocking(move || {
                load_or_analyze_paper_summary_sync(owner_id, tenant_for_task, input)
            })
        });
    let mut summaries: Vec<PaperProjectSummary> = futures_util::future::join_all(scan_tasks)
        .await
        .into_iter()
        .filter_map(|res| res.ok().and_then(|arc| (*arc).clone()))
        .collect();
    summaries.sort_by_key(|s| std::cmp::Reverse(s.compiled_at_ms.unwrap_or(0)));

    let payload = json!({ "projects": summaries });
    v4_conditional_read_response(method, headers, &payload, request_id)
}

/// `POST /api/v4/projects/{project_id}/paper-submission-override`
///
/// Record or clear one manuscript's user submission override in the project's
/// `.tofu/paper_submission_overrides.json`. A `force_submit` override records
/// the user's "force submit" decision; it never changes the honest
/// gate-derived verdict projected by `paper-overview`.
pub(super) async fn handle_paper_submission_override(
    routes: &NativeRoutes,
    project_id_param: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Project not found", path, request_id);
    }
    let data = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["manuscript_id", "force_submit", "reason", "project_path"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let manuscript_id = data
        .get("manuscript_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if manuscript_id.is_empty()
        || manuscript_id.len() > 128
        || !manuscript_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return v4_bad_request(method, "manuscript_id is required", path, request_id);
    }
    let force_submit = data
        .get("force_submit")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reason = data
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if reason.chars().count() > 500 {
        return v4_bad_request(method, "reason is too long", path, request_id);
    }
    if force_submit && reason.is_empty() {
        return v4_bad_request(
            method,
            "reason is required for force submit",
            path,
            request_id,
        );
    }
    let project_path = data.get("project_path").and_then(Value::as_str);
    let project = match resolve_authorized_project(
        routes,
        owner_id,
        project_id_param,
        project_path,
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(project) => project,
        Err(resp) => return resp,
    };

    let root = project.canon_path.clone();
    let mid = manuscript_id.to_owned();
    let now_ms = now_millis();
    let written = crate::spawn_blocking(move || -> Result<Value, String> {
        let tofu_dir = root.join(".tofu");
        match std::fs::symlink_metadata(&tofu_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return Err("project .tofu path is not a directory".to_owned()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir_all(&tofu_dir).map_err(|e| e.to_string())?;
            }
            Err(err) => return Err(err.to_string()),
        }
        let target = root.join(tofu_paper::project_overview::SUBMISSION_OVERRIDE_REL_PATH);
        if let Ok(meta) = std::fs::symlink_metadata(&target) {
            if !meta.file_type().is_file() {
                return Err("override path is not a regular file".to_owned());
            }
        }
        let mut doc = std::fs::read(&target)
            .ok()
            .filter(|bytes| bytes.len() <= 256 * 1024)
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        doc.insert(
            "schema".to_owned(),
            Value::String(tofu_paper::project_overview::SUBMISSION_OVERRIDE_SCHEMA.to_owned()),
        );
        let mut manuscripts = doc
            .get("manuscripts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let override_value = if force_submit {
            let row = json!({
                "force_submit": true,
                "reason": reason,
                "updated_at_ms": now_ms,
            });
            manuscripts.insert(mid.clone(), row.clone());
            row
        } else {
            manuscripts.remove(&mid);
            Value::Null
        };
        doc.insert("manuscripts".to_owned(), Value::Object(manuscripts));
        let rendered =
            serde_json::to_string_pretty(&Value::Object(doc)).map_err(|err| err.to_string())?;
        let suffix = random_hex(8).unwrap_or_else(|_| format!("{}", std::process::id()));
        let tmp = tofu_dir.join(format!(".paper_submission_overrides.{suffix}.tmp"));
        std::fs::write(&tmp, rendered.as_bytes()).map_err(|err| err.to_string())?;
        if let Err(err) = std::fs::rename(&tmp, &target) {
            let _ = std::fs::remove_file(&tmp);
            return Err(err.to_string());
        }
        Ok(json!({"manuscript_id": mid, "user_override": override_value}))
    })
    .await;
    match written {
        Ok(Ok(value)) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Ok(Err(detail)) => v4_bad_request(method, &detail, path, request_id),
        Err(_) => v4_internal_error(
            method,
            "Failed to record submission override",
            path,
            request_id,
        ),
    }
}

pub(super) async fn handle_paper_project_asset(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if !paper_document_tenant_matches(routes, principal) {
        return v4_not_found(method, "Paper asset not found", path, request_id);
    }

    let project_param = query_param(query, "project").unwrap_or_default();
    let path_param = query_param(query, "path");
    let Some(rel_file) = query_param(query, "file")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty() && s.chars().count() <= MAX_ASSET_REL_CHARS)
    else {
        return v4_bad_request(method, "file query parameter is required", path, request_id);
    };

    let Some(content_type) = paper_asset_mime_type(&rel_file) else {
        return v4_forbidden(
            method,
            "Asset file type is not allowed for paper previews",
            path,
            request_id,
        );
    };

    let project = match resolve_authorized_project(
        routes,
        owner_id,
        &project_param,
        path_param.as_deref(),
        method,
        path,
        request_id,
    )
    .await
    {
        Ok(p) => p,
        Err(resp) => return resp,
    };

    let root_clone = project.canon_path.clone();
    let rel_clone = rel_file.clone();
    let safe_target = match crate::spawn_blocking(move || {
        let target = paper_safe_path(&root_clone, &rel_clone)?;
        let meta = std::fs::symlink_metadata(&target)
            .map_err(|_| PaperBuildErr::new("source_path", "Paper asset is unavailable"))?;
        if !meta.file_type().is_file() {
            return Err(PaperBuildErr::new(
                "source_path",
                "Paper asset must be a regular file",
            ));
        }
        Ok(target)
    })
    .await
    {
        Ok(Ok(target)) => target,
        Ok(Err(err)) => {
            return v4_not_found(method, &err.message, path, request_id);
        }
        Err(_) => {
            return v4_internal_error(method, "Failed to resolve paper asset", path, request_id);
        }
    };

    let mut extra_headers: Vec<(HeaderName, HeaderValue)> =
        vec![(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"))];
    if content_type == "image/svg+xml" {
        extra_headers.push((CONTENT_SECURITY_POLICY, HeaderValue::from_static("sandbox")));
    }

    serve_conditional_file(
        method,
        headers,
        &safe_target,
        content_type,
        "private, no-cache",
        &extra_headers,
        "Paper asset not found",
        path,
        request_id,
    )
    .await
}

#[cfg(test)]
mod tests;
