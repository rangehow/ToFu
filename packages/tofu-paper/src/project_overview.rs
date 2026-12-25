//! Automatic paper-centric project detection, manuscript vitality parsing,
//! visual asset indexing, and deterministic 5-step "Fastest Path to Read"
//! guide synthesis.
//!
//! Pure Rust, read-only, symlink-refusing, zero `.unwrap()` in production code.
//! Reuses existing `tofu-paper` authorities (`tex_diagnostics`, `bib_citations`,
//! `pdf_text`, `review`) rather than duplicating parsers or rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{Read, Write as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use flate2::read::{GzDecoder, ZlibDecoder};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::bib_citations::{
    audit_citations_from_texts, parse_bib_entries, strip_tex_comments, MAX_BIB_ENTRIES,
};
use crate::pdf_text::extract_pdf_text;
use crate::review::extract_review_values;
use tofu_research::research::figure_depth_audit::{
    audit_figures_with_style, FigureAuditInput, FigureAuditSummary, FigureRole, PanelAlignment,
};
use tofu_research::research::figures::PalettePreset;

use crate::tex_diagnostics::{
    balanced_braces, check_wide_figure_pdf_heights, extract_latex_errors, overfull_boxes,
    pages_from_log_text, parse_synctex_struct, run_pure_source_checks, section_headings,
    ParsedSyncTex,
};

/// Directories skipped during manuscript source discovery (matching
/// `paper/documents.rs` + common language build/env directories and ToFu
/// operational trees).
const SOURCE_SKIP_DIRS: &[&str] = &[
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

/// Canonical Cargo target-directory metadata file (external Cargo contract).
const CARGO_RUSTC_INFO_FILENAME: &str = ".rustc_info.json";

/// Cache Directory Tagging Standard filename and required 43-byte ASCII prefix
/// (<https://bford.info/cachedir/>).
const CACHEDIR_TAG_FILENAME: &str = "CACHEDIR.TAG";
const CACHEDIR_TAG_SIGNATURE: &[u8; 43] = b"Signature: 8a477f597d28d172789f06886806bc55";

/// Git pathspecs used to discover manuscript sources, outputs, and review receipts.
pub const PAPER_GIT_PATHSPECS: &[&str] = &[
    "*.tex",
    "*.ltx",
    "*.bib",
    "*.pdf",
    "*paper_review*",
    "*paper_check*",
    "*review.md",
];

const FLOAT_ENVS: &[&str] = &[
    "figure",
    "figure*",
    "wrapfigure",
    "table",
    "table*",
    "wraptable",
    "sidewaystable",
    "longtable",
];

/// Subdirectories considered test/fixture trees that alone must not falsely
/// classify a non-paper software repository as a paper-centric project.
const FIXTURE_DIR_NAMES: &[&str] = &[
    "tests",
    "test",
    "__tests__",
    "fixtures",
    "testdata",
    "test_data",
    "golden",
    "examples",
];

/// Subdirectories holding standalone figure compiles, venue style kits,
/// templates, supplementary mirrors, backups, archives, or scratch outputs
/// that must not appear as primary manuscripts.
const AUX_MANUSCRIPT_DIR_NAMES: &[&str] = &[
    "figures",
    "figs",
    "fig",
    "style",
    "styles",
    "template",
    "templates",
    "supplementary",
    "supplement",
    "backup",
    "backups",
    "archive",
    "archives",
    "scratch",
];

/// Non-canonical copy/submission mirror directory segments demoted during
/// duplicate-title resolution (when a canonical `paper/` entry exists).
const COPY_MIRROR_DIR_NAMES: &[&str] = &[
    "anonymous_submission",
    "anon_submission",
    "anonymous",
    "anon",
    "submission",
    "submissions",
    "supplementary",
    "supplement",
    "out",
    "output",
    "outputs",
    "build",
    "_build",
];

/// LaTeX document classes representing standalone figure/poster compiles rather
/// than research manuscripts.
const NON_MANUSCRIPT_DOC_CLASSES: &[&str] = &["standalone", "preview", "tikzposter"];

/// Verbatim official venue style-guide template filenames bundled with ICML/ACL kits.
const BUNDLED_TEMPLATE_FILENAMES: &[&str] = &[
    "example_paper.tex",
    "acl_latex.tex",
    "emnlp_latex.tex",
    "naacl_latex.tex",
    "eacl_latex.tex",
    "arr_latex.tex",
    "icml_template.tex",
    "sample-sigconf.tex",
    "sample-acmsmall.tex",
    "egpaper_for_review.tex",
    "egpaper_final.tex",
];

/// Bounded header read size when scanning candidate `.tex` entrypoints for
/// `\documentclass`, title, and venue hints so large generated tables are never
/// slurped during discovery or `/api/v4/paper/projects` summary scans.
const MAX_TEX_HEADER_BYTES: usize = 64 * 1024;

/// Candidate directories relative to a manuscript or project root where
/// LaTeX build outputs (`.pdf`, `.log`, `.synctex.gz`) may live.
const BUILD_OUTPUT_SUBDIRS: &[&str] = &["", "build", "out", "output", "outputs", "_build"];

/// Candidate figure directories scanned relative to a manuscript root.
const FIGURE_SUBDIRS: &[&str] = &["figures", "figs", "fig", "images", "img", "assets"];

/// Previewable raster/vector image extensions renderable directly via `<img>`.
const PREVIEWABLE_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "svg", "gif"];

/// Graphic extensions searched when resolving `\includegraphics{stem}` without extension.
const GRAPHICS_SEARCH_EXTS: &[&str] = &["png", "jpg", "jpeg", "webp", "svg", "pdf", "eps"];

/// Single-authority decompressed SyncTeX size limit shared across
/// `project_overview`, `build_runner::synctex`, and
/// `packages/tofu-front-rs/host/src/routes/paper/synctex.rs`.
pub const MAX_SYNCTEX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

/// Exact filesystem metadata stamp used by callers for TTL-free cache invalidation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PaperFileStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    nlink: u64,
    len: u64,
    #[cfg(unix)]
    mtime_sec: i64,
    #[cfg(unix)]
    mtime_nsec: i64,
    #[cfg(unix)]
    ctime_sec: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified_ns: Option<u128>,
    is_dir: bool,
    is_file: bool,
    is_symlink: bool,
}

impl PaperFileStamp {
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        let ft = meta.file_type();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                dev: meta.dev(),
                ino: meta.ino(),
                nlink: meta.nlink(),
                len: meta.len(),
                mtime_sec: meta.mtime(),
                mtime_nsec: meta.mtime_nsec(),
                ctime_sec: meta.ctime(),
                ctime_nsec: meta.ctime_nsec(),
                is_dir: ft.is_dir(),
                is_file: ft.is_file(),
                is_symlink: ft.is_symlink(),
            }
        }
        #[cfg(not(unix))]
        {
            let modified_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos());
            Self {
                len: meta.len(),
                modified_ns,
                is_dir: ft.is_dir(),
                is_file: ft.is_file(),
                is_symlink: ft.is_symlink(),
            }
        }
    }

    pub fn from_symlink_path(path: &Path) -> Option<Self> {
        fs::symlink_metadata(path)
            .ok()
            .map(|meta| Self::from_metadata(&meta))
    }

    fn feed_hasher(&self, hasher: &mut Sha256) {
        #[cfg(unix)]
        {
            hasher.update(self.dev.to_le_bytes());
            hasher.update(self.ino.to_le_bytes());
            hasher.update(self.nlink.to_le_bytes());
            hasher.update(self.mtime_sec.to_le_bytes());
            hasher.update(self.mtime_nsec.to_le_bytes());
            hasher.update(self.ctime_sec.to_le_bytes());
            hasher.update(self.ctime_nsec.to_le_bytes());
        }
        #[cfg(not(unix))]
        {
            match self.modified_ns {
                Some(ns) => {
                    hasher.update([1u8]);
                    hasher.update(ns.to_le_bytes());
                }
                None => hasher.update([0u8]),
            }
        }
        hasher.update(self.len.to_le_bytes());
        hasher.update([
            u8::from(self.is_dir),
            u8::from(self.is_file),
            u8::from(self.is_symlink),
        ]);
    }
}

/// Exact set of filesystem paths and pre-read stamps observed during one
/// [`analyze_paper_project_with_manifest`] or [`analyze_paper_project_summary_with_manifest`] run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProjectWatchManifest {
    pub used_git: bool,
    pub captured_git_snapshot: bool,
    pub untracked_files_digest: Option<[u8; 32]>,
    pub git_status_digest: Option<[u8; 32]>,
    pub watched_dirs: Vec<(PathBuf, Option<PaperFileStamp>)>,
    pub watched_files: Vec<(PathBuf, Option<PaperFileStamp>)>,
    pub nested_git_markers: Vec<(PathBuf, Option<PaperFileStamp>)>,
    pub skipped_dir_markers: Vec<(PathBuf, Option<PaperFileStamp>)>,
    pub primary_pdf: Option<PathBuf>,
}

/// Hash a sorted list of `(path, Option<PaperFileStamp>)` entries into a SHA-256 digest.
pub fn digest_watched_stamps(entries: &[(PathBuf, Option<PaperFileStamp>)]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for (path, stamp) in entries {
        let raw = path.as_os_str().as_encoded_bytes();
        hasher.update((raw.len() as u64).to_le_bytes());
        hasher.update(raw);
        match stamp {
            Some(s) => {
                hasher.update([1u8]);
                s.feed_hasher(&mut hasher);
            }
            None => hasher.update([0u8]),
        }
    }
    hasher.finalize().into()
}

/// Return `true` iff every path's current `symlink_metadata` stamp matches `entries`.
pub fn watched_stamps_unchanged(entries: &[(PathBuf, Option<PaperFileStamp>)]) -> bool {
    entries
        .iter()
        .all(|(path, expected)| PaperFileStamp::from_symlink_path(path) == *expected)
}

#[derive(Default)]
struct WatchRecorder {
    used_git: bool,
    captured_git_snapshot: bool,
    untracked_files_digest: Option<[u8; 32]>,
    git_status_digest: Option<[u8; 32]>,
    dirs: BTreeMap<PathBuf, Option<PaperFileStamp>>,
    files: BTreeMap<PathBuf, Option<PaperFileStamp>>,
    nested_git_markers: BTreeMap<PathBuf, Option<PaperFileStamp>>,
    skipped_dir_markers: BTreeMap<PathBuf, Option<PaperFileStamp>>,
    primary_pdf: Option<PathBuf>,
}

impl WatchRecorder {
    fn record_dir(&mut self, dir: &Path) {
        if !self.dirs.contains_key(dir) {
            self.dirs
                .insert(dir.to_path_buf(), PaperFileStamp::from_symlink_path(dir));
        }
    }

    fn record_dir_with_stamp(&mut self, dir: PathBuf, stamp: Option<PaperFileStamp>) {
        self.dirs.entry(dir).or_insert(stamp);
    }

    fn record_file(&mut self, file: &Path) {
        if !self.files.contains_key(file) {
            self.files
                .insert(file.to_path_buf(), PaperFileStamp::from_symlink_path(file));
        }
    }

    fn record_file_with_stamp(&mut self, file: &Path, stamp: PaperFileStamp) {
        self.files.entry(file.to_path_buf()).or_insert(Some(stamp));
    }

    fn record_nested_git_with_stamp(&mut self, marker: PathBuf, stamp: PaperFileStamp) {
        self.nested_git_markers.entry(marker).or_insert(Some(stamp));
    }

    fn record_skipped_dir_marker_with_stamp(&mut self, marker: PathBuf, stamp: PaperFileStamp) {
        self.skipped_dir_markers
            .entry(marker)
            .or_insert(Some(stamp));
    }

    fn finish(self) -> ProjectWatchManifest {
        ProjectWatchManifest {
            used_git: self.used_git,
            captured_git_snapshot: self.captured_git_snapshot,
            untracked_files_digest: self.untracked_files_digest,
            git_status_digest: self.git_status_digest,
            watched_dirs: self.dirs.into_iter().collect(),
            watched_files: self.files.into_iter().collect(),
            nested_git_markers: self.nested_git_markers.into_iter().collect(),
            skipped_dir_markers: self.skipped_dir_markers.into_iter().collect(),
            primary_pdf: self.primary_pdf,
        }
    }
}

/// Optional retained build metadata provided by the HTTP host when storage
/// holds an active or completed `paper_build` receipt for this project.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct RetainedBuildHint {
    pub main_file: String,
    pub document_id: String,
    pub build_id: String,
    pub status: String,
    pub pdf_url: Option<String>,
    pub compiled_at_ms: Option<i64>,
    pub page_count: Option<usize>,
    pub error_messages: Vec<String>,
}

/// Optional cached peer-review summary provided by the HTTP host when Tofu's
/// paper review cache holds a review for this manuscript's PDF hash.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CachedReviewHint {
    pub venue: Option<String>,
    pub review_body: String,
}

/// Inputs to [`analyze_paper_project`].
#[derive(Clone, Debug, Default)]
pub struct PaperOverviewInput {
    pub project_id: String,
    pub project_path: PathBuf,
    pub project_name: String,
    /// Asset URL prefix used to build authenticated workspace asset URLs,
    /// e.g. `"/api/v4/paper/project-asset?project=<id>&file="`.
    pub asset_url_prefix: String,
    pub retained_builds: Vec<RetainedBuildHint>,
    pub cached_review: Option<CachedReviewHint>,
    pub now_ms: i64,
}

/// Top-level response payload for `GET /api/v4/projects/{project_id}/paper-overview`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperProjectOverview {
    pub project_id: String,
    pub project_path: String,
    pub project_name: String,
    pub is_paper_project: bool,
    pub primary_manuscript_id: Option<String>,
    pub manuscripts: Vec<PaperManuscriptOverview>,
    /// Number of `\documentclass` `.tex` files excluded as standalone figures,
    /// style templates, auxiliary/supplementary/backup trees, fixtures, or
    /// duplicate copies of a canonical manuscript.
    #[serde(default)]
    pub excluded_aux_count: usize,
    pub scanned_at_ms: i64,
}

/// Compact per-paper descriptor included inside [`PaperProjectSummary::papers`]
/// for multi-paper project listings.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperBriefSummary {
    pub id: String,
    pub title: String,
    pub venue_hint: Option<String>,
    /// Target venue resolved from `.tofu_paper_meta.json` when declared, falling
    /// back to `venue_hint` (e.g. `"ACL 2027"` rather than bare `"ACL"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_venue: Option<String>,
    pub compile_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compiled_at_ms: Option<i64>,
    #[serde(default)]
    pub pdf_is_stale: bool,
    pub page_count: usize,
    pub main_tex_path: Option<String>,
    pub pdf_url: Option<String>,
    /// Honest submission readiness verdict (`green|amber|red|unknown`).
    #[serde(default)]
    pub verdict: String,
    #[serde(default)]
    pub open_blocker_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_scale_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_accepted_ccfa: Option<bool>,
    #[serde(default)]
    pub force_submit: bool,
}

/// Lightweight project-level summary for Paper Mode's "Project Papers" switcher.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperProjectSummary {
    pub project_id: String,
    pub project_path: String,
    pub project_name: String,
    pub manuscript_id: String,
    pub title: String,
    pub venue_hint: Option<String>,
    pub compile_status: String,
    pub compiled_at_ms: Option<i64>,
    pub pdf_is_stale: bool,
    pub pdf_url: Option<String>,
    pub page_count: usize,
    pub figure_count: usize,
    pub table_count: usize,
    pub citation_count: usize,
    pub review_score: Option<String>,
    pub open_blocker_count: usize,
    /// Aggregated submission readiness verdict across every manuscript in the
    /// project (worst of `red > amber > unknown > green`). A single non-green
    /// manuscript keeps the project out of `green`; `unknown` never passes.
    #[serde(default)]
    pub verdict: String,
    pub manuscript_count: usize,
    #[serde(default)]
    pub excluded_aux_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub papers: Vec<PaperBriefSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperManuscriptOverview {
    pub id: String,
    pub title: String,
    pub authors: Vec<String>,
    pub venue_hint: Option<String>,
    pub abstract_text: String,
    pub main_tex_path: Option<String>,
    pub source_files: Vec<PaperSourceFileInfo>,
    pub pdf_rel_path: Option<String>,
    pub pdf_url: Option<String>,
    pub compile_status: String,
    pub compiled_at_ms: Option<i64>,
    pub pdf_is_stale: bool,
    pub page_count: usize,
    pub word_count: usize,
    pub figure_count: usize,
    pub table_count: usize,
    pub citation_count: usize,
    pub bib_entry_count: usize,
    pub sections: Vec<PaperSectionItem>,
    pub figures: Vec<PaperVisualAsset>,
    pub check_health: PaperCheckHealth,
    #[serde(default)]
    pub submission_readiness: SubmissionReadiness,
    /// Deterministic venue submission-policy projection. Only present when the
    /// manuscript declares a venue and at least one author; missing or
    /// unverified policy data stays explicit `unknown` / `partial`, never green
    /// or a numeric 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_policy: Option<SubmissionPolicySummary>,
    pub recent_changes: PaperRecentChanges,
    pub reading_guide: Vec<ReadingGuideStep>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperSourceFileInfo {
    pub path: String,
    pub role: String,
    pub line_count: usize,
    pub word_count: usize,
    pub modified_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperSectionItem {
    pub index: usize,
    pub level: usize,
    pub number: String,
    pub title: String,
    pub summary: String,
    pub anchor: String,
    pub source_file: String,
    pub line: usize,
    pub page_hint: Option<usize>,
    pub word_count: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperVisualAsset {
    pub kind: String,
    pub index: usize,
    pub label: String,
    pub caption: String,
    pub section: String,
    pub asset_rel_path: Option<String>,
    pub file_url: Option<String>,
    pub previewable: bool,
    pub source_file: String,
    pub line: Option<usize>,
    pub page_hint: Option<usize>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimulatedReview {
    pub venue: String,
    pub axes: Value,
    pub revision_plan: String,
}

/// Venue-policy gate result for one manuscript, driven by the shipped pinned
/// venue catalogue (`tofu_research::research::venue::audit_venue_conformance`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VenueGateSummary {
    pub venue: Option<String>,
    pub stage: Option<String>,
    pub paper_type: Option<String>,
    pub passed: Option<bool>,
    pub page_limit: Option<u32>,
    #[serde(default)]
    pub errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Canonical submission-readiness verdict: any value outside the four honest
/// states normalizes to `unknown` so unrecognized or empty verdicts never pass.
pub fn normalize_submission_verdict(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "green" => "green",
        "amber" => "amber",
        "red" => "red",
        _ => "unknown",
    }
}

/// Severity rank used when aggregating manuscripts into one project verdict.
/// `unknown` ranks above `green` so missing evidence never counts as a pass.
pub fn submission_verdict_severity(verdict: &str) -> u8 {
    match normalize_submission_verdict(verdict) {
        "red" => 3,
        "amber" => 2,
        "unknown" => 1,
        _ => 0,
    }
}

/// Effective per-manuscript verdict for shared project acceptance: a `green`
/// claim that still carries blocking gaps is downgraded to `amber`.
pub fn effective_submission_verdict(verdict: &str, blocking_gaps: &[String]) -> &'static str {
    let normalized = normalize_submission_verdict(verdict);
    if normalized == "green" && !blocking_gaps.is_empty() {
        "amber"
    } else {
        normalized
    }
}

/// Aggregate per-manuscript verdicts into one honest project verdict using
/// `red > amber > unknown > green`; an empty input is `unknown`, never `green`.
pub fn aggregate_submission_verdicts<I>(verdicts: I) -> &'static str
where
    I: IntoIterator<Item = &'static str>,
{
    let mut worst = "green";
    let mut seen = false;
    for verdict in verdicts {
        seen = true;
        if submission_verdict_severity(verdict) > submission_verdict_severity(worst) {
            worst = normalize_submission_verdict(verdict);
        }
    }
    if seen {
        worst
    } else {
        "unknown"
    }
}

/// Simulated peer-review summary projected from the existing `paper_review`
/// receipt / cached Paper Mode review. Always `simulated: true`; never
/// presented as a real reviewer verdict.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SimulatedReviewSummary {
    pub simulated: bool,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overall_score: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub axes: Value,
    #[serde(default)]
    pub revision_plan: String,
    #[serde(default)]
    pub weaknesses: Vec<String>,
}

/// User override recorded for one manuscript. `force_submit` records the
/// user's "force submit" decision ("投炸弹"); it never rewrites the honest
/// gate-derived verdict.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubmissionOverride {
    #[serde(default)]
    pub force_submit: bool,
    #[serde(default)]
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubmissionGateSummary {
    pub blockers: usize,
    pub warnings: usize,
    pub passed_checks: bool,
    pub compile_status: String,
    pub has_source_checks: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
}

/// Per-paper submission readiness verdict for the target venue.
///
/// `verdict` is one of `green` (ready to submit), `amber` (needs revision or
/// unverified venue/review), `red` (blocking gate failures) or `unknown` (no
/// evaluation signal yet). Derived deterministically from existing source/LaTeX
/// checks, `paper_review` receipts and the venue-policy gate — never from
/// fabricated numbers.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubmissionReadiness {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    pub verdict: String,
    #[serde(default)]
    pub reasons: Vec<String>,
    #[serde(default)]
    pub blocking_gaps: Vec<String>,
    #[serde(default)]
    pub next_actions: Vec<String>,
    #[serde(default)]
    pub gate_summary: SubmissionGateSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue_policy: Option<VenueGateSummary>,
    /// Deterministic figure depth/style/readability gate. Any finding or
    /// unverified presentation metric blocks submission readiness.
    #[serde(default)]
    pub figure_audit: FigureAuditSummary,
    /// Deterministic CCF-A body-fill, anti-Limitations-padding, section-anatomy,
    /// and rich appendix completeness gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completeness_audit:
        Option<tofu_research::research::paper_depth::ManuscriptCompletenessAudit>,
    /// Deterministic physical PDF geometry & float-physics audit (`pdftotext -bbox-layout`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_layout_physics: Option<crate::pdf_layout_physics::PdfLayoutPhysicsAudit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_review: Option<SimulatedReviewSummary>,
    /// Verified multi-model CCF-A panel review summary when `.tofu/paper_panel_review.json`
    /// matches the current compiled PDF SHA-256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_model_panel: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_override: Option<SubmissionOverride>,
}

/// Machine-readable venue submission-policy projection mounted on the
/// manuscript overview. `status` is one of `ok`, `partial`, `unknown`, or
/// `limit_exceeded`; missing policy facts never collapse to green or 0.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubmissionPolicySummary {
    pub venue: String,
    pub status: String,
    pub unknown: bool,
    pub limit_exceeded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_status: Option<String>,
    #[serde(default)]
    pub findings: Vec<serde_json::Value>,
    #[serde(default)]
    pub counts: Vec<serde_json::Value>,
}

/// Project-relative path of the optional historical submission ledger.
pub const SUBMISSION_LEDGER_REL_PATH: &str = ".tofu/venue_submission_ledger.json";

/// Evaluate venue submission policy through the pure `tofu-research` evaluator
/// and project its report deterministically. Missing/unverified policy data is
/// preserved as `unknown`/`partial` findings with `null` counts.
pub fn derive_submission_policy_summary(
    venue: &str,
    authors: &[tofu_research::research::submission_policy::AuthorIdentity],
    ledger: &[tofu_research::research::submission_policy::HistoryEntry],
    policy_file: Option<&tofu_research::research::submission_policy::PolicyFile>,
) -> SubmissionPolicySummary {
    let report = tofu_research::research::submission_policy::evaluate_submission(
        policy_file,
        venue,
        authors,
        ledger,
    );
    let status = serde_json::to_value(report.status())
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_owned());
    let document_status = policy_file
        .map(|file| file.document_status)
        .and_then(|d| serde_json::to_value(d).ok())
        .and_then(|v| v.as_str().map(str::to_owned));
    SubmissionPolicySummary {
        venue: report.venue.clone(),
        status,
        unknown: report.has_unknown(),
        limit_exceeded: report.has_limit_exceeded(),
        document_status,
        findings: report
            .findings
            .iter()
            .map(|f| serde_json::to_value(f).unwrap_or(Value::Null))
            .collect(),
        counts: report
            .counts
            .iter()
            .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
            .collect(),
    }
}

/// Mount the submission-policy block only when the manuscript declares a venue
/// and at least one author; otherwise return `None` (legacy overview unchanged).
fn derive_overview_submission_policy(
    root: &Path,
    venue: Option<&str>,
    authors: &[String],
) -> Option<SubmissionPolicySummary> {
    use tofu_research::research::submission_policy::{AuthorIdentity, HistoryEntry};
    let venue = venue.map(str::trim).filter(|s| !s.is_empty())?;
    if authors.is_empty() {
        return None;
    }
    let identities: Vec<AuthorIdentity> = authors
        .iter()
        .map(|name| AuthorIdentity {
            author_id: name.trim().to_owned(),
            orcid: None,
            openreview_email: None,
        })
        .collect();
    let ledger: Vec<HistoryEntry> = fs::read_to_string(root.join(SUBMISSION_LEDGER_REL_PATH))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    let policy_file = tofu_research::research::submission_policy::bundled_policy_file().ok();
    Some(derive_submission_policy_summary(
        venue,
        &identities,
        &ledger,
        policy_file.as_ref(),
    ))
}

/// Project-relative path of the user submission-override document.
pub const SUBMISSION_OVERRIDE_REL_PATH: &str = ".tofu/paper_submission_overrides.json";
/// Schema id written into the submission-override document.
pub const SUBMISSION_OVERRIDE_SCHEMA: &str = "tofu.paper.submission-override/v1";

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperCheckHealth {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paper_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub simulated_review: Option<SimulatedReview>,
    pub review_score: Option<String>,
    pub review_venue: Option<String>,
    pub review_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<String>,
    pub open_blocker_count: usize,
    pub warning_count: usize,
    pub passed_checks: bool,
    pub issues: Vec<PaperCheckIssue>,
    #[serde(skip, default)]
    has_local_review_venue: bool,
    #[serde(skip, default)]
    has_local_review_issues: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperCheckIssue {
    pub severity: String,
    pub code: String,
    pub message: String,
    pub source_file: String,
    pub line: Option<usize>,
    pub page_hint: Option<usize>,
    pub source: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct PaperRecentChanges {
    pub is_git_repo: bool,
    pub summary: String,
    pub changed_files: Vec<PaperChangedFile>,
    pub recent_commits: Vec<PaperRecentCommit>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperChangedFile {
    pub path: String,
    pub status: String,
    pub section_hints: Vec<String>,
    pub modified_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaperRecentCommit {
    pub sha: String,
    pub summary: String,
    pub timestamp_ms: Option<i64>,
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReadingGuideStep {
    pub step: usize,
    pub id: String,
    pub title: String,
    pub summary: String,
    pub bullets: Vec<String>,
    pub section_anchor: String,
    pub section_title: String,
    pub source_file: String,
    pub line: Option<usize>,
    pub page_hint: Option<usize>,
    pub asset_urls: Vec<String>,
    pub status: String,
}

/// Deterministic 16-hex identifier derived from a canonical/normalized project path.
pub fn stable_project_id(normalized_path: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(normalized_path.as_bytes());
    let hex_full = hex::encode(hasher.finalize());
    hex_full.chars().take(16).collect()
}

fn stable_manuscript_id(main_rel: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(main_rel.as_bytes());
    let hex_full = hex::encode(hasher.finalize());
    hex_full.chars().take(16).collect()
}

fn compile_regex(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

fn re_input_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\(?:input|include|subfile|import\{[^}]*\})\s*\{([^}]+)\}"))
        .as_ref()
}

fn re_graphicspath() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\graphicspath\s*\{((?:\s*\{[^}]*\}\s*)+)\}"))
        .as_ref()
}

fn re_bib_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_regex(r"\\(?:bibliography|addbibresource)\s*(?:\[[^\]]*\])?\s*\{([^}]+)\}")
    })
    .as_ref()
}

fn re_cite_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_regex(
            r"\\(?:cite|citep|citet|citealp|citealt|citeauthor|citeyear|autocite|parencite|textcite|footcite|nocite|Citep|Citet)\*?(?:\[[^\]]*\]){0,2}\s*\{([^}]+)\}",
        )
    })
    .as_ref()
}

fn re_label_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\label\s*\{([^}]+)\}"))
        .as_ref()
}

fn re_includegraphics() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\includegraphics\*?\s*(?:\[[^\]]*\])?\s*\{([^}]+)\}"))
        .as_ref()
}

fn re_documentclass_pkg() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_regex(r"\\(?:documentclass|usepackage)\s*(?:\[[^\]]*\])?\s*\{([^}]+)\}")
    })
    .as_ref()
}

fn re_item_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\item\b(?:\[[^\]]*\])?"))
        .as_ref()
}

fn re_inline_macro() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        compile_regex(
            r"\\(?:textbf|textit|emph|texttt|textsc|textrm|textsf|underline|mbox|hbox|mathrm|mathbf|mathcal|text|color\{[^}]*\}|textcolor\{[^}]*\})\s*\{([^{}]*)\}",
        )
    })
    .as_ref()
}

fn re_remaining_cmd() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\[a-zA-Z@]+\*?(?:\[[^\]]*\])?"))
        .as_ref()
}

fn re_linebreak_with_opt() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\\\\\*?(?:\s*\[[^\]]*\])?"))
        .as_ref()
}

/// Keep complete math spans opaque to both prose cleanup and sentence splitting.
/// Consume escaped dollar signs separately so they cannot open an expression.
fn guide_math() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(concat!(
            r"(?s)\\\$|\$\$.+?\$\$|\$(?:\\.|[^$\\])+\$|\\\(.+?\\\)|\\\[.+?\\\]",
            r"|\\begin\{equation\*?\}.+?\\end\{equation\*?\}",
            r"|\\begin\{align\*?\}.+?\\end\{align\*?\}",
        ))
        .expect("static math delimiters")
    })
}

fn iter_latex_environments<'a>(
    text: &'a str,
    names: &[&str],
) -> Vec<(&'a str, std::ops::Range<usize>, &'a str)> {
    let mut results = Vec::new();
    let mut cursor = 0usize;
    let needle = "\\begin{";
    while let Some(rel_idx) = text[cursor..].find(needle) {
        let start = cursor + rel_idx;
        let name_start = start + needle.len();
        let Some(close_brace_rel) = text[name_start..].find('}') else {
            break;
        };
        let env_name = text[name_start..name_start + close_brace_rel].trim();
        let body_start = name_start + close_brace_rel + 1;
        if !names.contains(&env_name) {
            cursor = body_start;
            continue;
        }
        let end_tag = format!("\\end{{{env_name}}}");
        if let Some(end_rel) = text[body_start..].find(&end_tag) {
            let body_end = body_start + end_rel;
            cursor = body_end + end_tag.len();
            results.push((env_name, start..cursor, &text[body_start..body_end]));
        } else {
            cursor = body_start;
        }
    }
    results
}

fn re_abstract_env() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"(?s)\\begin\{abstract\}(.*?)\\end\{abstract\}"))
        .as_ref()
}

fn path_to_posix(root: &Path, target: &Path) -> Option<String> {
    let rel = target.strip_prefix(root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            parts.push(seg.to_string_lossy().into_owned());
        }
    }
    Some(parts.join("/"))
}

fn file_mtime_ms(path: &Path) -> Option<i64> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_millis()).ok()
}

fn file_mtime_ms_from_meta(meta: &fs::Metadata) -> Option<i64> {
    if meta.file_type().is_symlink() || !meta.is_file() {
        return None;
    }
    let dur = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(dur.as_millis()).ok()
}

/// Resolve `target` against a pre-canonicalized `canon_root` without following
/// symlinks or escaping `canon_root`. Avoids calling `fs::canonicalize` on the
/// common path where `target` is already lexically inside `canon_root`.
fn resolve_safe_regular_file(canon_root: &Path, target: &Path) -> Option<(PathBuf, fs::Metadata)> {
    if let Ok(rel) = target.strip_prefix(canon_root) {
        let mut lexical_only = true;
        let mut cursor = canon_root.to_path_buf();
        let mut last_meta: Option<fs::Metadata> = None;
        for comp in rel.components() {
            match comp {
                Component::Normal(seg) => {
                    cursor.push(seg);
                    let meta = fs::symlink_metadata(&cursor).ok()?;
                    if meta.file_type().is_symlink() {
                        return None;
                    }
                    last_meta = Some(meta);
                }
                Component::CurDir => {}
                _ => {
                    lexical_only = false;
                    break;
                }
            }
        }
        if lexical_only {
            let meta = last_meta?;
            return meta.file_type().is_file().then_some((cursor, meta));
        }
    }
    let canon_target = fs::canonicalize(target).ok()?;
    if !canon_target.starts_with(canon_root) {
        return None;
    }
    let rel = canon_target.strip_prefix(canon_root).ok()?;
    let mut cursor = canon_root.to_path_buf();
    let mut last_meta: Option<fs::Metadata> = None;
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cursor.push(seg);
            let meta = fs::symlink_metadata(&cursor).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
            last_meta = Some(meta);
        }
    }
    let meta = last_meta?;
    meta.file_type().is_file().then_some((canon_target, meta))
}

fn safe_read_file_inside(canon_root: &Path, target: &Path) -> Option<Vec<u8>> {
    let (resolved, _) = resolve_safe_regular_file(canon_root, target)?;
    crate::build_runner::read_regular_nofollow_bounded(
        &resolved,
        MAX_SYNCTEX_DECOMPRESSED_BYTES as u64,
    )
    .ok()
}

fn safe_read_file_prefix_inside(
    canon_root: &Path,
    target: &Path,
    max_bytes: usize,
) -> Option<Vec<u8>> {
    let (resolved, _) = resolve_safe_regular_file(canon_root, target)?;
    let file = crate::build_runner::open_regular_nofollow(&resolved).ok()?;
    let mut out = Vec::new();
    file.take(max_bytes as u64).read_to_end(&mut out).ok()?;
    Some(out)
}

fn is_source_skip_rel_path(rel_posix: &str) -> bool {
    rel_posix.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        SOURCE_SKIP_DIRS.contains(&lower.as_str())
    })
}

fn is_fixture_rel_path(rel_posix: &str) -> bool {
    rel_posix.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        FIXTURE_DIR_NAMES.contains(&lower.as_str())
    })
}

fn is_backup_or_archive_segment(lower: &str) -> bool {
    lower.starts_with("backup_")
        || lower.starts_with("backup-")
        || lower.starts_with("backups_")
        || lower.starts_with("backups-")
        || lower.starts_with("archive_")
        || lower.starts_with("archive-")
}

fn is_aux_manuscript_rel_path(rel_posix: &str) -> bool {
    let parts: Vec<&str> = rel_posix.split('/').collect();
    // Inspect parent directory segments (not the filename itself).
    let dir_parts = if parts.len() > 1 {
        &parts[..parts.len() - 1]
    } else {
        &[]
    };
    dir_parts.iter().any(|seg| {
        let lower = seg.to_ascii_lowercase();
        AUX_MANUSCRIPT_DIR_NAMES.contains(&lower.as_str())
            || is_backup_or_archive_segment(&lower)
            || lower.ends_with("_style")
            || lower.ends_with("-style")
            || lower.ends_with("_template")
            || lower.ends_with("-template")
    })
}

fn is_copy_mirror_rel_path(rel_posix: &str) -> bool {
    let parts: Vec<&str> = rel_posix.split('/').collect();
    let dir_parts = if parts.len() > 1 {
        &parts[..parts.len() - 1]
    } else {
        &[]
    };
    dir_parts.iter().any(|seg| {
        let lower = seg.to_ascii_lowercase();
        COPY_MIRROR_DIR_NAMES.contains(&lower.as_str()) || is_backup_or_archive_segment(&lower)
    })
}

fn is_escaped_by_backslash(bytes: &[u8], pos: usize) -> bool {
    let mut backslashes = 0usize;
    let mut k = pos;
    while k > 0 && bytes[k - 1] == b'\\' {
        backslashes += 1;
        k -= 1;
    }
    backslashes % 2 == 1
}

fn skip_balanced_brackets(text: &str, open_byte_pos: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if bytes.get(open_byte_pos).copied() != Some(b'[') {
        return None;
    }
    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut pos = open_byte_pos;
    while pos < bytes.len() {
        let b = bytes[pos];
        let escaped = is_escaped_by_backslash(bytes, pos);
        if !escaped {
            match b {
                b'{' => brace_depth += 1,
                b'}' if brace_depth > 0 => brace_depth -= 1,
                b'[' if brace_depth == 0 => bracket_depth += 1,
                b']' if brace_depth == 0 => {
                    bracket_depth -= 1;
                    if bracket_depth == 0 {
                        return Some(pos + 1);
                    }
                }
                _ => {}
            }
        }
        pos += 1;
    }
    None
}

fn extract_documentclass(raw: &str) -> Option<String> {
    let stripped = strip_tex_comments(raw);
    let bytes = stripped.as_bytes();
    let needle = "\\documentclass";
    let mut pos = 0usize;
    while let Some(idx) = stripped[pos..].find(needle) {
        let abs_idx = pos + idx;
        if abs_idx > 0 && bytes[abs_idx - 1] == b'\\' {
            pos = abs_idx + needle.len();
            continue;
        }
        let mut cursor = abs_idx + needle.len();
        if stripped[cursor..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            pos = cursor;
            continue;
        }
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'[' {
            let Some(after_opt) = skip_balanced_brackets(&stripped, cursor) else {
                break;
            };
            cursor = after_opt;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
        }
        if cursor < bytes.len() && bytes[cursor] == b'{' {
            let (inner, _) = balanced_braces(&stripped, cursor);
            let cls = inner.trim().to_ascii_lowercase();
            return Some(cls);
        }
        pos = abs_idx + needle.len();
    }
    None
}

fn is_bundled_template_tex(rel_posix: &str, extracted_title: Option<&str>) -> bool {
    let base = rel_posix
        .rsplit('/')
        .next()
        .unwrap_or(rel_posix)
        .to_ascii_lowercase();
    if BUNDLED_TEMPLATE_FILENAMES.contains(&base.as_str())
        || base.starts_with("example_paper")
        || base.ends_with("_template.tex")
        || base.ends_with("-template.tex")
        || base.ends_with("_style.tex")
        || base.ends_with("-style.tex")
    {
        return true;
    }
    if let Some(title) = extracted_title {
        let norm = normalize_title_key(title);
        let is_instruction_title = norm.starts_with("submission and formatting instructions for ")
            || norm.starts_with("formatting instructions for ")
            || norm.starts_with("instructions for acl proceedings")
            || norm.starts_with("instructions for emnlp proceedings")
            || norm.starts_with("instructions for naacl proceedings");
        let stem = base
            .strip_suffix(".tex")
            .or_else(|| base.strip_suffix(".ltx"))
            .unwrap_or(&base);
        let looks_template_stem = stem.contains("example")
            || stem.contains("template")
            || stem.contains("sample")
            || stem.contains("style")
            || stem.contains("instruction")
            || stem.contains("guide")
            || stem.starts_with("icml")
            || stem.starts_with("acl_")
            || stem.starts_with("neurips")
            || stem.starts_with("iclr");
        if is_instruction_title && looks_template_stem {
            return true;
        }
    }
    false
}

fn normalize_title_key(title: &str) -> String {
    let mut out = String::with_capacity(title.len());
    let mut prev_space = true;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_owned()
}

fn unwrap_texorpdfstring(input: &str) -> String {
    let cmd = "\\texorpdfstring";
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel_idx) = input[cursor..].find(cmd) {
        let abs_idx = cursor + rel_idx;
        let after_cmd = abs_idx + cmd.len();
        if input[after_cmd..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            out.push_str(&input[cursor..after_cmd]);
            cursor = after_cmd;
            continue;
        }
        let mut scan = after_cmd;
        while let Some(ch) = input[scan..].chars().next() {
            if ch.is_ascii_whitespace() {
                scan += ch.len_utf8();
            } else {
                break;
            }
        }
        if !input[scan..].starts_with('{') {
            out.push_str(&input[cursor..after_cmd]);
            cursor = after_cmd;
            continue;
        }
        let (_, after_first) = balanced_braces(input, scan);
        let mut scan2 = after_first;
        while let Some(ch) = input[scan2..].chars().next() {
            if ch.is_ascii_whitespace() {
                scan2 += ch.len_utf8();
            } else {
                break;
            }
        }
        if !input[scan2..].starts_with('{') {
            out.push_str(&input[cursor..after_cmd]);
            cursor = after_cmd;
            continue;
        }
        let (pdf_str, after_second) = balanced_braces(input, scan2);
        out.push_str(&input[cursor..abs_idx]);
        out.push_str(&pdf_str);
        cursor = after_second;
    }
    out.push_str(&input[cursor..]);
    out
}

fn clean_latex_prose(raw: &str) -> String {
    let mut text = unwrap_texorpdfstring(&strip_tex_comments(raw));
    // Remove \thanks{...}, \footnote{...}, \label{...}, \vspace{...}, \hspace{...}
    for cmd in [
        "\\thanks",
        "\\footnote",
        "\\label",
        "\\vspace*",
        "\\vspace",
        "\\hspace*",
        "\\hspace",
        "\\index",
        "\\input",
        "\\include",
        "\\bibliography",
        "\\bibliographystyle",
    ] {
        text = strip_command_with_braces(&text, cmd);
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for span in guide_math().find_iter(&text) {
        out.push_str(&clean_non_math(&text[cursor..span.start()]));
        out.push_str(span.as_str());
        cursor = span.end();
    }
    out.push_str(&clean_non_math(&text[cursor..]));
    collapse_whitespace(&out)
}

fn clean_non_math(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let mut text = strip_command_with_braces(raw, "\\begin");
    text = strip_command_with_braces(&text, "\\end");
    // Replace inline formatting macros iteratively
    if let Some(re) = re_inline_macro() {
        for _ in 0..8 {
            let next = re.replace_all(&text, "$1").into_owned();
            if next == text {
                break;
            }
            text = next;
        }
    }
    if let Some(re) = re_linebreak_with_opt() {
        text = re.replace_all(&text, " ").into_owned();
    }
    text = text
        .replace("\\newline", " ")
        .replace("\\par", "\n")
        .replace('~', " ")
        .replace("\\&", "&")
        .replace("\\%", "%")
        .replace("\\_", "_")
        .replace("\\#", "#")
        .replace("``", "\"")
        .replace("''", "\"")
        .replace("---", " — ")
        .replace("--", "–");
    if let Some(re) = re_remaining_cmd() {
        text = re.replace_all(&text, " ").into_owned();
    }
    text = text.replace(['{', '}'], "");
    text
}

fn strip_command_with_braces(input: &str, cmd: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel_idx) = input[cursor..].find(cmd) {
        let abs_idx = cursor + rel_idx;
        let after_cmd = abs_idx + cmd.len();
        let next_ch = input[after_cmd..].chars().next();
        if next_ch.is_some_and(|c| c.is_ascii_alphabetic()) {
            out.push_str(&input[cursor..after_cmd]);
            cursor = after_cmd;
            continue;
        }
        out.push_str(&input[cursor..abs_idx]);
        let mut scan = after_cmd;
        while let Some(ch) = input[scan..].chars().next() {
            if ch.is_ascii_whitespace() {
                scan += ch.len_utf8();
            } else {
                break;
            }
        }
        if input[scan..].starts_with('{') {
            let (_, end) = balanced_braces(input, scan);
            cursor = end;
        } else {
            cursor = after_cmd;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

fn is_preceded_by_macro_def(stripped: &str, cmd_start: usize) -> bool {
    let before = stripped[..cmd_start].trim_end();
    if before.ends_with("\\def")
        || before.ends_with("\\gdef")
        || before.ends_with("\\edef")
        || before.ends_with("\\xdef")
        || before.ends_with("\\let")
    {
        return true;
    }
    if let Some(without_brace) = before.strip_suffix('{') {
        let head = without_brace.trim_end().trim_end_matches('*').trim_end();
        return head.ends_with("\\newcommand")
            || head.ends_with("\\renewcommand")
            || head.ends_with("\\providecommand")
            || head.ends_with("\\DeclareRobustCommand");
    }
    false
}

fn extract_braced_command_arg(text: &str, command: &str) -> Option<String> {
    let stripped = strip_tex_comments(text);
    let mut cursor = 0usize;
    while let Some(rel_idx) = stripped[cursor..].find(command) {
        let abs_idx = cursor + rel_idx;
        let after_cmd = abs_idx + command.len();
        if is_escaped_by_backslash(stripped.as_bytes(), abs_idx) {
            cursor = after_cmd;
            continue;
        }
        if is_preceded_by_macro_def(&stripped, abs_idx) {
            cursor = after_cmd;
            continue;
        }
        if stripped[after_cmd..]
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
        {
            cursor = after_cmd;
            continue;
        }
        let mut scan = after_cmd;
        while let Some(ch) = stripped[scan..].chars().next() {
            if ch.is_ascii_whitespace() {
                scan += ch.len_utf8();
            } else {
                break;
            }
        }
        // Optional short argument [...] before {...} (balanced for nested brackets/braces).
        if stripped[scan..].starts_with('[') {
            if let Some(after_opt) = skip_balanced_brackets(&stripped, scan) {
                scan = after_opt;
                while let Some(ch) = stripped[scan..].chars().next() {
                    if ch.is_ascii_whitespace() {
                        scan += ch.len_utf8();
                    } else {
                        break;
                    }
                }
            } else {
                cursor = after_cmd;
                continue;
            }
        }
        if stripped[scan..].starts_with('{') {
            let (inner, _) = balanced_braces(&stripped, scan);
            return Some(inner);
        }
        cursor = after_cmd;
    }
    None
}

/// Extract a clean single-line manuscript title across `\icmltitle{...}`
/// (including multi-line definitions inside `\twocolumn[...]`), `\title{...}` /
/// `\title[short]{...}`, and `\icmltitlerunning{...}` fallback.
pub fn extract_manuscript_title(main_raw: &str, combined_raw: Option<&str>) -> Option<String> {
    let commands = ["\\icmltitle", "\\title", "\\icmltitlerunning"];
    for cmd in commands {
        if let Some(raw) = extract_braced_command_arg(main_raw, cmd) {
            let cleaned = clean_latex_prose(&raw);
            if !cleaned.is_empty() {
                return Some(cleaned);
            }
        }
    }
    if let Some(combined) = combined_raw {
        for cmd in commands {
            if let Some(raw) = extract_braced_command_arg(combined, cmd) {
                let cleaned = clean_latex_prose(&raw);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

fn extract_authors(tex: &str) -> Vec<String> {
    let Some(raw) = extract_braced_command_arg(tex, "\\author") else {
        return Vec::new();
    };
    let without_thanks = strip_command_with_braces(&raw, "\\thanks");
    let without_affil = strip_command_with_braces(&without_thanks, "\\affil");
    let without_inst = strip_command_with_braces(&without_affil, "\\institute");
    let without_email = strip_command_with_braces(&without_inst, "\\email");
    let without_sup = strip_command_with_braces(&without_email, "\\textsuperscript");

    let mut authors = Vec::new();
    let mut seen = HashSet::new();
    for chunk in without_sup.split("\\and") {
        // Author blocks often put affiliation lines after the first `\\`.
        let first_line = chunk.split("\\\\").next().unwrap_or(chunk);
        for candidate in first_line.split([',', ';']) {
            let cleaned = clean_latex_prose(candidate)
                .trim_matches(|c: char| matches!(c, '*' | '†' | '‡' | '§' | ',' | '.' | ' '))
                .to_owned();
            if cleaned.len() < 2
                || cleaned.contains('@')
                || cleaned.to_ascii_lowercase().contains("university")
                || cleaned.to_ascii_lowercase().contains("institute")
                || cleaned.to_ascii_lowercase().contains("department")
                || cleaned.to_ascii_lowercase().contains("laboratory")
                || cleaned.to_ascii_lowercase().contains("anonymous")
            {
                continue;
            }
            if seen.insert(cleaned.to_ascii_lowercase()) {
                authors.push(cleaned);
            }
        }
    }
    authors
}

fn detect_venue_hint(tex: &str) -> Option<String> {
    let venues: &[(&str, &str)] = &[
        ("neurips", "NeurIPS"),
        ("nips", "NeurIPS"),
        ("iclr", "ICLR"),
        ("icml", "ICML"),
        ("emnlp", "EMNLP"),
        ("naacl", "NAACL"),
        ("eacl", "EACL"),
        ("acl", "ACL"),
        ("cvpr", "CVPR"),
        ("iccv", "ICCV"),
        ("eccv", "ECCV"),
        ("aaai", "AAAI"),
        ("ijcai", "IJCAI"),
        ("kdd", "KDD"),
        ("sigir", "SIGIR"),
        ("www", "WWW"),
        ("sigmod", "SIGMOD"),
        ("vldb", "VLDB"),
        ("osdi", "OSDI"),
        ("sosp", "SOSP"),
        ("nsdi", "NSDI"),
        ("ieeetran", "IEEE"),
        ("acmart", "ACM"),
        ("llncs", "Springer LNCS"),
        ("arxiv", "arXiv"),
    ];
    let stripped = strip_tex_comments(tex);
    let mut pkg_haystack = String::new();
    if let Some(re) = re_documentclass_pkg() {
        for cap in re.captures_iter(&stripped) {
            if let Some(m) = cap.get(1) {
                pkg_haystack.push_str(m.as_str());
                pkg_haystack.push(' ');
            }
        }
    }
    let pkg_lower = pkg_haystack.to_ascii_lowercase();
    for (needle, label) in venues {
        if pkg_lower.contains(needle) {
            return Some((*label).to_owned());
        }
    }
    if stripped.contains("\\icmltitle") {
        return Some("ICML".to_owned());
    }
    // Fallback: inspect top preamble comment lines only when no package/class matched
    // (skipping negative disclaimers like "template (ICML 2027) is NOT applied").
    let mut comment_haystack = String::new();
    for line in tex.lines().take(60) {
        let lower_line = line.to_ascii_lowercase();
        if lower_line.contains("not applied") || lower_line.contains("without ") {
            continue;
        }
        comment_haystack.push_str(&lower_line);
        comment_haystack.push(' ');
    }
    for (needle, label) in venues {
        if comment_haystack.contains(needle) {
            return Some((*label).to_owned());
        }
    }
    None
}

fn count_words(text: &str) -> usize {
    let mut words = 0usize;
    let mut in_word = false;
    for ch in text.chars() {
        let is_cjk = matches!(
            ch as u32,
            0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
        );
        if is_cjk {
            if in_word {
                in_word = false;
            }
            words += 1;
        } else if ch.is_alphanumeric() {
            if !in_word {
                words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    words
}

fn slugify_anchor(input: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && (ch.is_whitespace() || ch == '-' || ch == '_' || ch == ':') {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_owned()
}

const QUERY_VALUE_ENCODE_SET: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

fn build_asset_url(prefix: &str, rel_posix: &str) -> String {
    let encoded: String =
        percent_encoding::utf8_percent_encode(rel_posix, QUERY_VALUE_ENCODE_SET).to_string();
    format!("{prefix}{encoded}")
}

fn line_number_at_byte(text: &str, byte_idx: usize) -> usize {
    let end = byte_idx.min(text.len());
    text.as_bytes()[..end]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

fn first_sentences(prose: &str, max_sentences: usize) -> String {
    let cleaned = collapse_whitespace(prose);
    if cleaned.is_empty() || max_sentences == 0 {
        return String::new();
    }
    let end = sentence_ends(&cleaned)
        .nth(max_sentences - 1)
        .unwrap_or(cleaned.len());
    cleaned[..end].trim().to_owned()
}

fn sentence_ends(text: &str) -> impl Iterator<Item = usize> + '_ {
    let mut math = guide_math().find_iter(text).peekable();
    text.char_indices().filter_map(move |(index, ch)| {
        if !matches!(ch, '.' | '!' | '?' | '。' | '！' | '？') {
            return None;
        }
        while math.peek().is_some_and(|span| span.end() <= index) {
            math.next();
        }
        if math.peek().is_some_and(|span| span.start() <= index) {
            return None;
        }
        let end = index + ch.len_utf8();
        if ch == '.' {
            if text[end..].starts_with(|c: char| !c.is_whitespace()) {
                return None;
            }
            let last = text[..index].split_whitespace().next_back().unwrap_or("");
            if matches!(
                last.to_ascii_lowercase().as_str(),
                "fig" | "eq" | "tab" | "sec" | "al" | "e.g" | "i.e" | "vs" | "dr" | "prof"
            ) {
                return None;
            }
        }
        Some(end)
    })
}

fn is_review_receipt_name(lower: &str) -> bool {
    lower == "paper_review.json"
        || lower == "paper_check.json"
        || lower == "paper_review.md"
        || lower == "review.md"
        || (lower.contains("paper_review") && (lower.ends_with(".json") || lower.ends_with(".md")))
}

fn classify_project_file(
    path: PathBuf,
    tex_files: &mut Vec<PathBuf>,
    bib_files: &mut Vec<PathBuf>,
    pdf_files: &mut Vec<PathBuf>,
    review_files: &mut Vec<PathBuf>,
) {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tex") || lower.ends_with(".ltx") {
        tex_files.push(path);
    } else if lower.ends_with(".bib") {
        bib_files.push(path);
    } else if lower.ends_with(".pdf") {
        pdf_files.push(path);
    } else if is_review_receipt_name(&lower) {
        review_files.push(path);
    }
}

fn is_safe_regular_file_under(canon_root: &Path, path: &Path) -> bool {
    resolve_safe_regular_file(canon_root, path).is_some()
}

fn scan_tofu_review_receipts(
    canon_root: &Path,
    review_files: &mut Vec<PathBuf>,
    recorder: &mut WatchRecorder,
) {
    let tofu_dir = canon_root.join(".tofu");
    let Ok(meta) = fs::symlink_metadata(&tofu_dir) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    recorder.record_dir(&tofu_dir);
    let mut stack = vec![tofu_dir];
    while let Some(dir) = stack.pop() {
        recorder.record_dir(&dir);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let lower = name.to_ascii_lowercase();
            let path = entry.path();
            if ft.is_dir() {
                // Only inspect paper/review receipt subdirs under `.tofu/`; never descend
                // into operational trees such as `.tofu/worktrees`, `storage`, `logs`, or `cache`.
                if lower.starts_with("paper") || lower.starts_with("review") {
                    stack.push(path);
                }
            } else if ft.is_file() && is_review_receipt_name(&lower) {
                review_files.push(path);
            }
        }
    }
}

fn scan_gitignored_pdfs_in_build_dirs(
    canon_root: &Path,
    tex_files: &[PathBuf],
    pdf_files: &mut Vec<PathBuf>,
    recorder: &mut WatchRecorder,
) {
    let mut base_dirs: HashSet<PathBuf> = HashSet::new();
    base_dirs.insert(canon_root.to_path_buf());
    for tex in tex_files {
        if let Some(parent) = tex.parent() {
            base_dirs.insert(parent.to_path_buf());
        }
    }
    let mut seen: HashSet<PathBuf> = pdf_files.iter().cloned().collect();
    for base in base_dirs {
        for sub in BUILD_OUTPUT_SUBDIRS {
            let dir = if sub.is_empty() {
                base.clone()
            } else {
                base.join(sub)
            };
            let Ok(meta) = fs::symlink_metadata(&dir) else {
                continue;
            };
            if !meta.file_type().is_dir() {
                continue;
            }
            recorder.record_dir(&dir);
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.to_ascii_lowercase().ends_with(".pdf") {
                    let path = entry.path();
                    if is_safe_regular_file_under(canon_root, &path) && seen.insert(path.clone()) {
                        recorder.record_file(&path);
                        pdf_files.push(path);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
static TEST_GIT_INVOCATIONS: OnceLock<std::sync::Mutex<HashMap<PathBuf, Vec<Vec<String>>>>> =
    OnceLock::new();

const GIT_READONLY_PREFIX_ARGS: &[&str] = &[
    "--no-optional-locks",
    "-c",
    "core.fsmonitor=false",
    "-c",
    "core.hooksPath=/dev/null",
];

fn build_git_readonly_command(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.args(GIT_READONLY_PREFIX_ARGS)
        .arg("-C")
        .arg(root)
        .args(args);
    cmd
}

#[cfg(test)]
fn record_test_git_invocation(root: &Path, args: &[&str]) {
    let mut full = Vec::with_capacity(GIT_READONLY_PREFIX_ARGS.len() + args.len());
    full.extend(GIT_READONLY_PREFIX_ARGS.iter().map(|s| (*s).to_owned()));
    full.extend(args.iter().map(|s| (*s).to_owned()));
    let mut guard = TEST_GIT_INVOCATIONS
        .get_or_init(|| std::sync::Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.entry(root.to_path_buf()).or_default().push(full);
}

fn run_git_readonly(root: &Path, args: &[&str]) -> Option<Output> {
    #[cfg(test)]
    record_test_git_invocation(root, args);
    let mut cmd = build_git_readonly_command(root, args);
    cmd.stdin(Stdio::null());
    let out = crate::build_runner::toolchain::run_command_bounded(
        &mut cmd,
        crate::build_runner::toolchain::helper_subprocess_timeout(),
        crate::build_runner::toolchain::subprocess_output_max_bytes(),
        "project_overview_git",
    )
    .ok()?;
    if out.stdout_truncated {
        return None;
    }
    Some(Output {
        status: out.status,
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn git_untracked_entries_stdout(root: &Path) -> Option<Vec<u8>> {
    let out = run_git_readonly(
        root,
        &[
            "ls-files",
            "-z",
            "--others",
            "--exclude-standard",
            "--directory",
            "--no-empty-directory",
        ],
    )?;
    out.status.success().then_some(out.stdout)
}

fn git_tracked_status_stdout(root: &Path) -> Option<Vec<u8>> {
    let out = run_git_readonly(root, &["status", "--porcelain", "--untracked-files=no"])?;
    out.status.success().then_some(out.stdout)
}

/// SHA-256 digest of collapsed untracked entries (`git --no-optional-locks ls-files -z
/// --others --exclude-standard --directory --no-empty-directory`) for exact cache
/// invalidation without descending into untracked directory trees via bare wildcard globs.
pub fn git_untracked_files_digest(canon_root: &Path) -> Option<[u8; 32]> {
    git_untracked_entries_stdout(canon_root).map(|bytes| Sha256::digest(&bytes).into())
}

/// SHA-256 digest of tracked repository status (`git --no-optional-locks status --porcelain
/// --untracked-files=no`) matching [`ProjectWatchManifest::git_status_digest`].
pub fn git_tracked_status_digest(canon_root: &Path) -> Option<[u8; 32]> {
    git_tracked_status_stdout(canon_root).map(|bytes| Sha256::digest(&bytes).into())
}

fn git_check_ignored_rel_paths(root: &Path, rel_paths: &[String]) -> Option<HashSet<String>> {
    if rel_paths.is_empty() {
        return Some(HashSet::new());
    }
    const ARGS: &[&str] = &["check-ignore", "-z", "--stdin"];
    #[cfg(test)]
    record_test_git_invocation(root, ARGS);
    let mut child = build_git_readonly_command(root, ARGS)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    let (write_ok, read_buf) = std::thread::scope(|s| {
        let writer = s.spawn(move || -> bool {
            for rel in rel_paths {
                if stdin.write_all(rel.as_bytes()).is_err() || stdin.write_all(&[0]).is_err() {
                    return false;
                }
            }
            drop(stdin);
            true
        });
        let mut buf = Vec::new();
        let read_res = stdout.read_to_end(&mut buf);
        let wrote = writer.join().unwrap_or(false);
        (wrote, read_res.ok().map(|_| buf))
    });
    let status = child.wait().ok()?;
    let buf = read_buf?;
    if !write_ok || !matches!(status.code(), Some(0 | 1)) {
        return None;
    }
    let mut ignored = HashSet::new();
    for raw in buf.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        if let Ok(rel) = std::str::from_utf8(raw) {
            ignored.insert(rel.to_owned());
        }
    }
    Some(ignored)
}

fn read_git_pointer_line(path: &Path) -> Option<String> {
    const MAX_POINTER_BYTES: usize = 4096;
    let file = crate::build_runner::open_regular_nofollow(path).ok()?;
    let mut buf = Vec::new();
    file.take((MAX_POINTER_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.len() > MAX_POINTER_BYTES {
        return None;
    }
    let text = String::from_utf8(buf).ok()?;
    Some(text.lines().next().unwrap_or("").trim().to_owned())
}

fn resolve_git_common_dir(canon_root: &Path) -> Option<PathBuf> {
    let dot_git = canon_root.join(".git");
    let meta = fs::symlink_metadata(&dot_git).ok()?;
    let git_dir = if meta.file_type().is_dir() {
        dot_git
    } else if meta.file_type().is_file() {
        let line = read_git_pointer_line(&dot_git)?;
        let raw = line.strip_prefix("gitdir:")?.trim();
        if raw.is_empty() {
            return None;
        }
        let cand = PathBuf::from(raw);
        if cand.is_absolute() {
            cand
        } else {
            canon_root.join(cand)
        }
    } else {
        return None;
    };
    Some(match read_git_pointer_line(&git_dir.join("commondir")) {
        Some(raw) if !raw.is_empty() => {
            let cand = PathBuf::from(&raw);
            if cand.is_absolute() {
                cand
            } else {
                git_dir.join(cand)
            }
        }
        _ => git_dir,
    })
}

fn has_gitignore_glob_meta(s: &str) -> bool {
    s.contains(['*', '?', '[', ']', '{', '}', '\\'])
}

/// Conservative summary of root `.gitignore` and `<common-dir>/info/exclude`
/// used to skip `git check-ignore` on untracked subtrees and candidate files
/// that no local root exclude rule can match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RootExcludeScope {
    anchored_prefixes: HashSet<String>,
    unanchored_ext_globs: HashSet<String>,
    unanchored_file_names: HashSet<String>,
    has_unanchored_dir_rule: bool,
    has_unanchored_file_rule: bool,
    has_unanchored_dotfile_rule: bool,
}

impl RootExcludeScope {
    fn for_repo(canon_root: &Path) -> Self {
        let mut scope = Self::default();
        scope.ingest_file(&canon_root.join(".gitignore"));
        if scope.is_unbounded() {
            return scope;
        }
        match resolve_git_common_dir(canon_root) {
            Some(common_dir) => scope.ingest_file(&common_dir.join("info/exclude")),
            None if fs::symlink_metadata(canon_root.join(".git")).is_ok() => {
                // Symlinked or unreadable `.git` pointer: fall back conservatively.
                scope.mark_unbounded();
            }
            None => {}
        }
        scope
    }

    fn is_unbounded(&self) -> bool {
        self.has_unanchored_dir_rule && self.has_unanchored_file_rule
    }

    fn mark_unbounded(&mut self) {
        self.has_unanchored_dir_rule = true;
        self.has_unanchored_file_rule = true;
    }

    fn ingest_file(&mut self, path: &Path) {
        let max_bytes = crate::build_runner::contract::limit("source_view_bytes");
        let bytes = match crate::build_runner::read_regular_nofollow_bounded(path, max_bytes) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                // Symlink, non-regular file, oversize exclude file, or I/O error:
                // fall back conservatively to `git check-ignore`.
                self.mark_unbounded();
                return;
            }
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            // Non-UTF-8: fall back conservatively.
            self.mark_unbounded();
            return;
        };
        for line in text.lines() {
            self.ingest_line(line);
            if self.is_unbounded() {
                break;
            }
        }
    }

    fn ingest_line(&mut self, raw_line: &str) {
        if self.is_unbounded() {
            return;
        }
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.starts_with('#') {
            return;
        }
        if line.contains('\\') {
            self.mark_unbounded();
            return;
        }
        let line = line.trim_end_matches(' ');
        if line.is_empty() {
            return;
        }
        let (pattern, negated) = match line.strip_prefix('!') {
            Some(rest) => (rest, true),
            None => (line, false),
        };
        if pattern.is_empty() {
            return;
        }
        let (body, dir_only) = match pattern.strip_suffix('/') {
            Some(stripped) => (stripped, true),
            None => (pattern, false),
        };
        if body.is_empty() || body.ends_with('/') {
            self.mark_unbounded();
            return;
        }
        // Per gitignore(5), a `/` at the beginning or middle anchors the pattern
        // to the repo root (including negated anchored rules like `!/foo/bar`).
        if body.contains('/') {
            let rel = body.strip_prefix('/').unwrap_or(body);
            let first_seg = rel.split('/').next().unwrap_or("");
            if first_seg.is_empty() || has_gitignore_glob_meta(first_seg) {
                self.mark_unbounded();
            } else if !is_skipped_untracked_dir_name(first_seg) {
                self.anchored_prefixes
                    .insert(first_seg.to_ascii_lowercase());
            }
            return;
        }
        // Unanchored negation (e.g. `!keep.tex`) can affect any subtree.
        if negated {
            self.mark_unbounded();
            return;
        }
        if !has_gitignore_glob_meta(body) {
            if is_skipped_untracked_dir_name(body) {
                if !dir_only {
                    self.unanchored_file_names.insert(body.to_ascii_lowercase());
                }
            } else {
                self.has_unanchored_dir_rule = true;
                if !dir_only {
                    self.has_unanchored_file_rule = true;
                }
            }
            return;
        }
        // Dot-prefixed unanchored globs (e.g. `.env.*`, `.*.swp`) cannot match
        // non-skipped directories because all dot-directories are skipped.
        if body.starts_with('.') {
            if !dir_only {
                self.has_unanchored_dotfile_rule = true;
            }
            return;
        }
        // Pure `*.ext` (or `*.ext/`) globs are tracked by extension so unrelated
        // directories and candidate files bypass `git check-ignore`, while still
        // checking any directory or file whose basename ends with `.ext`.
        if let Some(ext) = body.strip_prefix("*.") {
            if !ext.is_empty() && !ext.contains('.') && !has_gitignore_glob_meta(ext) {
                self.unanchored_ext_globs.insert(ext.to_ascii_lowercase());
                return;
            }
        }
        self.mark_unbounded();
    }

    fn matches_unanchored_ext(&self, name: &str) -> bool {
        if self.unanchored_ext_globs.is_empty() {
            return false;
        }
        let Some((_, ext)) = name.rsplit_once('.') else {
            return false;
        };
        !ext.is_empty()
            && self
                .unanchored_ext_globs
                .contains(&ext.to_ascii_lowercase())
    }

    fn check_subtree_dir_ignores_for(&self, dir_rel: &str) -> bool {
        if self.has_unanchored_dir_rule {
            return true;
        }
        let first_seg = dir_rel
            .trim_end_matches('/')
            .split('/')
            .next()
            .unwrap_or("");
        first_seg.is_empty()
            || self
                .anchored_prefixes
                .contains(&first_seg.to_ascii_lowercase())
    }

    #[cfg(test)]
    fn check_dir_ignores_for(&self, dir_rel: &str) -> bool {
        if self.check_subtree_dir_ignores_for(dir_rel) {
            return true;
        }
        let last_seg = dir_rel
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        self.matches_unanchored_ext(last_seg)
    }

    fn should_check_file_ignore(&self, rel: &str, subtree_check_ignores: bool) -> bool {
        if subtree_check_ignores || self.has_unanchored_file_rule {
            return true;
        }
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if self.has_unanchored_dotfile_rule && name.starts_with('.') {
            return true;
        }
        if self.matches_unanchored_ext(name) {
            return true;
        }
        !self.unanchored_file_names.is_empty()
            && self
                .unanchored_file_names
                .contains(&name.to_ascii_lowercase())
    }
}

enum BuildCacheMarker {
    None,
    Prune(PathBuf, PaperFileStamp),
    InvalidTag(PathBuf, PaperFileStamp),
}

fn inspect_build_cache_marker(dir: &Path) -> BuildCacheMarker {
    let rustc_info = dir.join(CARGO_RUSTC_INFO_FILENAME);
    if let Ok(meta) = fs::symlink_metadata(&rustc_info) {
        if meta.file_type().is_file() {
            return BuildCacheMarker::Prune(rustc_info, PaperFileStamp::from_metadata(&meta));
        }
    }
    let tag_path = dir.join(CACHEDIR_TAG_FILENAME);
    match crate::build_runner::open_regular_nofollow(&tag_path) {
        Ok(mut file) => {
            let Ok(meta) = file.metadata() else {
                return BuildCacheMarker::None;
            };
            let stamp = PaperFileStamp::from_metadata(&meta);
            if meta.len() >= CACHEDIR_TAG_SIGNATURE.len() as u64 {
                let mut header = [0u8; CACHEDIR_TAG_SIGNATURE.len()];
                if file.read_exact(&mut header).is_ok() && &header == CACHEDIR_TAG_SIGNATURE {
                    return BuildCacheMarker::Prune(tag_path, stamp);
                }
            }
            BuildCacheMarker::InvalidTag(tag_path, stamp)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => BuildCacheMarker::None,
        Err(_) => match fs::symlink_metadata(&tag_path) {
            Ok(meta) => {
                BuildCacheMarker::InvalidTag(tag_path, PaperFileStamp::from_metadata(&meta))
            }
            Err(_) => BuildCacheMarker::None,
        },
    }
}

fn is_skipped_untracked_dir_name(name: &str) -> bool {
    name == ".tofu"
        || name.starts_with('.')
        || SOURCE_SKIP_DIRS.contains(&name.to_ascii_lowercase().as_str())
}

fn has_skipped_untracked_dir_segment(dir_rel: &str) -> bool {
    dir_rel.split('/').any(is_skipped_untracked_dir_name)
}

fn has_skipped_untracked_parent_dir(file_rel: &str) -> bool {
    file_rel
        .rsplit_once('/')
        .is_some_and(|(parent, _)| has_skipped_untracked_dir_segment(parent))
}

fn matches_paper_git_pathspec(file_name: &str) -> bool {
    let lower = file_name.to_ascii_lowercase();
    lower.ends_with(".tex")
        || lower.ends_with(".ltx")
        || lower.ends_with(".bib")
        || lower.ends_with(".pdf")
        || lower.contains("paper_review")
        || lower.contains("paper_check")
        || lower.ends_with("review.md")
}

fn resolve_safe_dir_under(canon_root: &Path, dir_rel: &str) -> Option<(PathBuf, PaperFileStamp)> {
    let mut cursor = canon_root.to_path_buf();
    let mut last_meta: Option<fs::Metadata> = None;
    for seg in dir_rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
        cursor.push(seg);
        let meta = fs::symlink_metadata(&cursor).ok()?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return None;
        }
        last_meta = Some(meta);
    }
    let meta = last_meta?;
    Some((cursor, PaperFileStamp::from_metadata(&meta)))
}

struct UntrackedFileCandidate {
    path: PathBuf,
    rel: String,
    is_paper: bool,
    is_relevant: bool,
    check_ignores: bool,
}

#[derive(Default)]
struct UntrackedSubtreeResult {
    dirs: Vec<(PathBuf, Option<PaperFileStamp>)>,
    files: Vec<(PathBuf, Option<PaperFileStamp>)>,
    nested_git_markers: Vec<(PathBuf, PaperFileStamp)>,
    skipped_dir_markers: Vec<(PathBuf, PaperFileStamp)>,
    candidates: Vec<UntrackedFileCandidate>,
}

/// BFS across a single non-skipped untracked directory returned by
/// `git ls-files --others --exclude-standard --directory`, pruning nested `.git`
/// repos and canonical build-cache marker directories, and invoking
/// `git check-ignore` only when an exclude rule or nested `.gitignore` applies.
/// Returns `None` only when `git check-ignore` itself fails.
fn walk_untracked_subtree(
    canon_root: &Path,
    dir_rel: &str,
    exclude_scope: &RootExcludeScope,
) -> Option<UntrackedSubtreeResult> {
    struct UntrackedDirNode {
        path: PathBuf,
        rel: String,
        stamp: Option<PaperFileStamp>,
        invalid_tag: Option<(PathBuf, PaperFileStamp)>,
        check_dir_ignores: bool,
    }

    let mut result = UntrackedSubtreeResult::default();
    let Some((dir_path, dir_stamp)) = resolve_safe_dir_under(canon_root, dir_rel) else {
        return Some(result);
    };
    let nested_git = dir_path.join(".git");
    if let Ok(meta) = fs::symlink_metadata(&nested_git) {
        result
            .nested_git_markers
            .push((nested_git, PaperFileStamp::from_metadata(&meta)));
        return Some(result);
    }
    let root_invalid_tag = match inspect_build_cache_marker(&dir_path) {
        BuildCacheMarker::Prune(marker, stamp) => {
            result.skipped_dir_markers.push((marker, stamp));
            return Some(result);
        }
        BuildCacheMarker::InvalidTag(tag_path, stamp) => Some((tag_path, stamp)),
        BuildCacheMarker::None => None,
    };
    let mut root_check_dir_ignores = exclude_scope.check_subtree_dir_ignores_for(dir_rel);
    if let Some((parent_rel, _)) = dir_rel.rsplit_once('/') {
        let mut ancestor = canon_root.to_path_buf();
        for seg in parent_rel.split('/') {
            ancestor.push(seg);
            let gi = ancestor.join(".gitignore");
            if let Ok(meta) = fs::symlink_metadata(&gi) {
                result
                    .files
                    .push((gi, Some(PaperFileStamp::from_metadata(&meta))));
                root_check_dir_ignores = true;
            }
        }
    }

    let mut current_level = vec![UntrackedDirNode {
        path: dir_path,
        rel: dir_rel.to_owned(),
        stamp: Some(dir_stamp),
        invalid_tag: root_invalid_tag,
        check_dir_ignores: root_check_dir_ignores,
    }];

    while !current_level.is_empty() {
        let mut next_level: Vec<UntrackedDirNode> = Vec::new();
        for node in current_level {
            let dir_stamp = node
                .stamp
                .or_else(|| PaperFileStamp::from_symlink_path(&node.path));
            result.dirs.push((node.path.clone(), dir_stamp));
            if let Some((tag_path, tag_stamp)) = node.invalid_tag {
                result.files.push((tag_path, Some(tag_stamp)));
            }
            let Ok(entries) = fs::read_dir(&node.path) else {
                continue;
            };
            let mut child_check_ignores = node.check_dir_ignores;
            let mut local_subdirs: Vec<(PathBuf, String, Option<(PathBuf, PaperFileStamp)>)> =
                Vec::new();
            let mut local_candidates: Vec<(PathBuf, String, bool, bool)> = Vec::new();
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() {
                    continue;
                }
                let os_name = entry.file_name();
                let Some(name) = os_name.to_str() else {
                    continue;
                };
                let path = entry.path();
                if ft.is_dir() {
                    if is_skipped_untracked_dir_name(name) {
                        continue;
                    }
                    let nested_git = path.join(".git");
                    if let Ok(meta) = fs::symlink_metadata(&nested_git) {
                        result
                            .nested_git_markers
                            .push((nested_git, PaperFileStamp::from_metadata(&meta)));
                        continue;
                    }
                    let invalid_tag = match inspect_build_cache_marker(&path) {
                        BuildCacheMarker::Prune(marker, stamp) => {
                            result.skipped_dir_markers.push((marker, stamp));
                            continue;
                        }
                        BuildCacheMarker::InvalidTag(tag_path, stamp) => Some((tag_path, stamp)),
                        BuildCacheMarker::None => None,
                    };
                    let child_rel = format!("{}/{name}", node.rel);
                    local_subdirs.push((path, child_rel, invalid_tag));
                } else if ft.is_file() {
                    if name == ".gitignore" {
                        let stamp = PaperFileStamp::from_symlink_path(&path);
                        result.files.push((path, stamp));
                        child_check_ignores = true;
                        continue;
                    }
                    let is_paper = matches_paper_git_pathspec(name);
                    let child_rel = format!("{}/{name}", node.rel);
                    let is_relevant = is_manuscript_relevant_path(&child_rel);
                    if is_paper || is_relevant {
                        local_candidates.push((path, child_rel, is_paper, is_relevant));
                    }
                }
            }
            for (path, rel, is_paper, is_relevant) in local_candidates {
                result.candidates.push(UntrackedFileCandidate {
                    path,
                    rel,
                    is_paper,
                    is_relevant,
                    check_ignores: child_check_ignores,
                });
            }
            for (sub_path, sub_rel, invalid_tag) in local_subdirs {
                next_level.push(UntrackedDirNode {
                    path: sub_path,
                    rel: sub_rel,
                    stamp: None,
                    invalid_tag,
                    check_dir_ignores: child_check_ignores,
                });
            }
        }
        let dirs_to_check: Vec<String> = next_level
            .iter()
            .filter(|n| {
                n.check_dir_ignores
                    || exclude_scope
                        .matches_unanchored_ext(n.rel.rsplit('/').next().unwrap_or(&n.rel))
            })
            .map(|n| n.rel.clone())
            .collect();
        if !dirs_to_check.is_empty() {
            let ignored_dirs = git_check_ignored_rel_paths(canon_root, &dirs_to_check)?;
            if !ignored_dirs.is_empty() {
                next_level.retain(|n| !ignored_dirs.contains(&n.rel));
            }
        }
        current_level = next_level;
    }

    Some(result)
}

struct CollectedProjectFiles {
    tex_files: Vec<PathBuf>,
    bib_files: Vec<PathBuf>,
    pdf_files: Vec<PathBuf>,
    review_files: Vec<PathBuf>,
    untracked_relevant_files: Vec<String>,
}

fn collect_project_files_via_git(
    canon_root: &Path,
    recorder: &mut WatchRecorder,
) -> Option<CollectedProjectFiles> {
    if !canon_root.join(".git").exists() {
        return None;
    }
    let mut cached_args: Vec<&str> = Vec::with_capacity(4 + PAPER_GIT_PATHSPECS.len());
    cached_args.extend_from_slice(&["ls-files", "-z", "--cached", "--"]);
    cached_args.extend_from_slice(PAPER_GIT_PATHSPECS);
    let (cached_stdout, others_stdout) = std::thread::scope(|s| {
        let others_handle = s.spawn(|| git_untracked_entries_stdout(canon_root));
        let cached = run_git_readonly(canon_root, &cached_args)
            .filter(|out| out.status.success())
            .map(|out| out.stdout);
        let others = others_handle.join().ok().flatten();
        (cached, others)
    });
    let cached_stdout = cached_stdout?;
    let others_stdout = others_stdout?;
    let untracked_digest: [u8; 32] = Sha256::digest(&others_stdout).into();

    let mut tex_files = Vec::new();
    let mut bib_files = Vec::new();
    let mut pdf_files = Vec::new();
    let mut review_files = Vec::new();
    let mut untracked_relevant_files = Vec::new();
    let mut seen = HashSet::new();

    // 1. Tracked (index-only) paper files matching `PAPER_GIT_PATHSPECS`.
    for raw in cached_stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw) else {
            continue;
        };
        if rel.starts_with(".tofu/") || is_source_skip_rel_path(rel) {
            continue;
        }
        let full = canon_root.join(rel);
        if !seen.insert(full.clone()) {
            continue;
        }
        let Some((resolved, meta)) = resolve_safe_regular_file(canon_root, &full) else {
            continue;
        };
        if let Some(parent) = resolved.parent() {
            recorder.record_dir(parent);
        }
        recorder.record_file_with_stamp(&resolved, PaperFileStamp::from_metadata(&meta));
        classify_project_file(
            resolved,
            &mut tex_files,
            &mut bib_files,
            &mut pdf_files,
            &mut review_files,
        );
    }

    // 2. Untracked entries collapsed to directory boundaries; walk only non-skipped
    //    untracked dirs in Rust so `.tofu/`, dot-dirs, `SOURCE_SKIP_DIRS`, nested
    //    `.git` repos, and canonical build-cache marker directories are never traversed.
    let mut top_level_dir_rels: Vec<String> = Vec::new();
    let mut seen_untracked_dirs: HashSet<String> = HashSet::new();

    for raw in others_stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw) else {
            continue;
        };
        if let Some(dir_rel) = rel.strip_suffix('/') {
            if dir_rel.is_empty()
                || has_skipped_untracked_dir_segment(dir_rel)
                || !seen_untracked_dirs.insert(dir_rel.to_owned())
            {
                continue;
            }
            top_level_dir_rels.push(dir_rel.to_owned());
            continue;
        }

        if rel.starts_with(".tofu/") || has_skipped_untracked_parent_dir(rel) {
            continue;
        }
        let file_name = rel.rsplit('/').next().unwrap_or(rel);
        if file_name == ".gitignore" {
            recorder.record_file(&canon_root.join(rel));
            continue;
        }
        let is_paper = matches_paper_git_pathspec(file_name);
        let is_relevant = is_manuscript_relevant_path(rel);
        if !is_paper && !is_relevant {
            continue;
        }
        let full = canon_root.join(rel);
        let Some((resolved, meta)) = resolve_safe_regular_file(canon_root, &full) else {
            continue;
        };
        if is_relevant {
            untracked_relevant_files.push(rel.to_owned());
        }
        if is_paper && seen.insert(resolved.clone()) {
            if let Some(parent) = resolved.parent() {
                recorder.record_dir(parent);
            }
            recorder.record_file_with_stamp(&resolved, PaperFileStamp::from_metadata(&meta));
            classify_project_file(
                resolved,
                &mut tex_files,
                &mut bib_files,
                &mut pdf_files,
                &mut review_files,
            );
        }
    }

    // Traverse top-level untracked subtrees concurrently without an artificial
    // worker cap (AGENTS.md Principle 3), merging results in sorted order so
    // discovered files and `ProjectWatchManifest` entries stay deterministic.
    top_level_dir_rels.sort();
    let exclude_scope = if top_level_dir_rels.is_empty() {
        RootExcludeScope::default()
    } else {
        RootExcludeScope::for_repo(canon_root)
    };
    let subtree_results = match top_level_dir_rels.len() {
        0 => Vec::new(),
        1 => vec![walk_untracked_subtree(
            canon_root,
            &top_level_dir_rels[0],
            &exclude_scope,
        )?],
        _ => std::thread::scope(|s| -> Option<Vec<UntrackedSubtreeResult>> {
            enum Slot<'scope> {
                Spawned(std::thread::ScopedJoinHandle<'scope, Option<UntrackedSubtreeResult>>),
                Inline(Option<UntrackedSubtreeResult>),
            }
            let scope_ref = &exclude_scope;
            let mut slots = Vec::with_capacity(top_level_dir_rels.len());
            for dir_rel in &top_level_dir_rels {
                match std::thread::Builder::new().spawn_scoped(s, move || {
                    walk_untracked_subtree(canon_root, dir_rel, scope_ref)
                }) {
                    Ok(handle) => slots.push(Slot::Spawned(handle)),
                    Err(_) => slots.push(Slot::Inline(walk_untracked_subtree(
                        canon_root, dir_rel, scope_ref,
                    ))),
                }
            }
            let mut merged = Vec::with_capacity(slots.len());
            for slot in slots {
                let item = match slot {
                    Slot::Spawned(handle) => handle.join().ok().flatten()?,
                    Slot::Inline(res) => res?,
                };
                merged.push(item);
            }
            Some(merged)
        })?,
    };

    let mut raw_untracked_candidates: Vec<UntrackedFileCandidate> = Vec::new();
    for subtree in subtree_results {
        for (dir, stamp) in subtree.dirs {
            recorder.record_dir_with_stamp(dir, stamp);
        }
        for (file, stamp) in subtree.files {
            if let Some(stamp) = stamp {
                recorder.record_file_with_stamp(&file, stamp);
            } else {
                recorder.files.entry(file).or_insert(None);
            }
        }
        for (marker, stamp) in subtree.nested_git_markers {
            recorder.record_nested_git_with_stamp(marker, stamp);
        }
        for (marker, stamp) in subtree.skipped_dir_markers {
            recorder.record_skipped_dir_marker_with_stamp(marker, stamp);
        }
        raw_untracked_candidates.extend(subtree.candidates);
    }

    raw_untracked_candidates.sort_by(|a, b| a.rel.cmp(&b.rel).then_with(|| a.path.cmp(&b.path)));
    raw_untracked_candidates.dedup_by(|a, b| a.rel == b.rel && a.path == b.path);

    if !raw_untracked_candidates.is_empty() {
        let candidate_rels: Vec<String> = raw_untracked_candidates
            .iter()
            .filter(|c| exclude_scope.should_check_file_ignore(&c.rel, c.check_ignores))
            .map(|c| c.rel.clone())
            .collect();
        let ignored_files = if candidate_rels.is_empty() {
            HashSet::new()
        } else {
            git_check_ignored_rel_paths(canon_root, &candidate_rels)?
        };
        for cand in raw_untracked_candidates {
            if ignored_files.contains(&cand.rel) {
                continue;
            }
            let Some((resolved, meta)) = resolve_safe_regular_file(canon_root, &cand.path) else {
                continue;
            };
            if cand.is_relevant {
                untracked_relevant_files.push(cand.rel);
            }
            if cand.is_paper && seen.insert(resolved.clone()) {
                if let Some(parent) = resolved.parent() {
                    recorder.record_dir(parent);
                }
                recorder.record_file_with_stamp(&resolved, PaperFileStamp::from_metadata(&meta));
                classify_project_file(
                    resolved,
                    &mut tex_files,
                    &mut bib_files,
                    &mut pdf_files,
                    &mut review_files,
                );
            }
        }
    }

    recorder.used_git = true;
    recorder.untracked_files_digest = Some(untracked_digest);
    recorder.record_dir(canon_root);

    scan_gitignored_pdfs_in_build_dirs(canon_root, &tex_files, &mut pdf_files, recorder);
    scan_tofu_review_receipts(canon_root, &mut review_files, recorder);
    for file in &review_files {
        recorder.record_file(file);
    }

    tex_files.sort();
    tex_files.dedup();
    bib_files.sort();
    bib_files.dedup();
    pdf_files.sort();
    pdf_files.dedup();
    review_files.sort();
    review_files.dedup();
    untracked_relevant_files.sort();
    untracked_relevant_files.dedup();
    Some(CollectedProjectFiles {
        tex_files,
        bib_files,
        pdf_files,
        review_files,
        untracked_relevant_files,
    })
}

fn collect_project_files(canon_root: &Path, recorder: &mut WatchRecorder) -> CollectedProjectFiles {
    if let Some(git_files) = collect_project_files_via_git(canon_root, recorder) {
        return git_files;
    }

    let mut tex_files = Vec::new();
    let mut bib_files = Vec::new();
    let mut pdf_files = Vec::new();
    let mut review_files = Vec::new();
    let mut stack = vec![canon_root.to_path_buf()];

    while let Some(dir) = stack.pop() {
        recorder.record_dir(&dir);
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if ft.is_dir() {
                let lower = name.to_ascii_lowercase();
                if name == ".tofu" {
                    // Handled via shallow receipt-only scanner below so `.tofu/worktrees`
                    // and other operational trees are never walked.
                    continue;
                }
                if name.starts_with('.') {
                    continue;
                }
                if SOURCE_SKIP_DIRS.contains(&lower.as_str()) {
                    continue;
                }
                // Never cross into nested independent Git repositories (including broken
                // `.git` symlinks) or canonical build-cache directories.
                let nested_git = path.join(".git");
                if let Ok(meta) = fs::symlink_metadata(&nested_git) {
                    recorder.record_nested_git_with_stamp(
                        nested_git,
                        PaperFileStamp::from_metadata(&meta),
                    );
                    continue;
                }
                match inspect_build_cache_marker(&path) {
                    BuildCacheMarker::Prune(marker, stamp) => {
                        recorder.record_skipped_dir_marker_with_stamp(marker, stamp);
                        continue;
                    }
                    BuildCacheMarker::InvalidTag(tag_path, stamp) => {
                        recorder.record_file_with_stamp(&tag_path, stamp);
                    }
                    BuildCacheMarker::None => {}
                }
                stack.push(path);
            } else if ft.is_file() {
                let before_total =
                    tex_files.len() + bib_files.len() + pdf_files.len() + review_files.len();
                let path_for_stamp = path.clone();
                classify_project_file(
                    path,
                    &mut tex_files,
                    &mut bib_files,
                    &mut pdf_files,
                    &mut review_files,
                );
                let after_total =
                    tex_files.len() + bib_files.len() + pdf_files.len() + review_files.len();
                if after_total > before_total {
                    recorder.record_file(&path_for_stamp);
                }
            }
        }
    }

    scan_tofu_review_receipts(canon_root, &mut review_files, recorder);
    for file in &review_files {
        recorder.record_file(file);
    }

    tex_files.sort();
    tex_files.dedup();
    bib_files.sort();
    bib_files.dedup();
    pdf_files.sort();
    pdf_files.dedup();
    review_files.sort();
    review_files.dedup();
    CollectedProjectFiles {
        tex_files,
        bib_files,
        pdf_files,
        review_files,
        untracked_relevant_files: Vec::new(),
    }
}

fn resolve_tex_input_path(canon_root: &Path, base_dir: &Path, raw_ref: &str) -> Option<PathBuf> {
    let trimmed = raw_ref.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains("..") {
        return None;
    }
    let candidates = if trimmed.to_ascii_lowercase().ends_with(".tex")
        || trimmed.to_ascii_lowercase().ends_with(".ltx")
    {
        vec![base_dir.join(trimmed), canon_root.join(trimmed)]
    } else {
        vec![
            base_dir.join(format!("{trimmed}.tex")),
            base_dir.join(trimmed),
            canon_root.join(format!("{trimmed}.tex")),
        ]
    };
    for cand in candidates {
        if let Some((resolved, _)) = resolve_safe_regular_file(canon_root, &cand) {
            return Some(resolved);
        }
    }
    None
}

/// Expand the manuscript's `\input`/`\include`/`\subfile` tree in exact document
/// reading order, preserving `(rel_posix, raw_text, mtime_ms)` per file.
fn expand_manuscript_sources(
    canon_root: &Path,
    main_file: &Path,
    recorder: &mut WatchRecorder,
) -> Vec<(String, String, Option<i64>)> {
    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let main_dir = main_file.parent().unwrap_or(canon_root);

    fn walk(
        canon_root: &Path,
        main_dir: &Path,
        current: &Path,
        visited: &mut HashSet<PathBuf>,
        ordered: &mut Vec<(String, String, Option<i64>)>,
        recorder: &mut WatchRecorder,
    ) {
        let Some((resolved, meta)) = resolve_safe_regular_file(canon_root, current) else {
            return;
        };
        if !visited.insert(resolved.clone()) {
            return;
        }
        recorder.record_file_with_stamp(&resolved, PaperFileStamp::from_metadata(&meta));
        let Ok(bytes) = fs::read(&resolved) else {
            return;
        };
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let Some(rel) = path_to_posix(canon_root, &resolved) else {
            return;
        };
        let mtime = file_mtime_ms_from_meta(&meta);
        let stripped = strip_tex_comments(&raw);
        let mut child_refs = Vec::new();
        if let Some(re) = re_input_cmd() {
            for cap in re.captures_iter(&stripped) {
                if let Some(m) = cap.get(1) {
                    child_refs.push(m.as_str().to_owned());
                }
            }
        }
        ordered.push((rel, raw, mtime));
        let cur_dir = resolved.parent().unwrap_or(main_dir);
        for child_ref in child_refs {
            let resolved_child = resolve_tex_input_path(canon_root, cur_dir, &child_ref)
                .or_else(|| resolve_tex_input_path(canon_root, main_dir, &child_ref));
            if let Some(child_path) = resolved_child {
                walk(
                    canon_root,
                    main_dir,
                    &child_path,
                    visited,
                    ordered,
                    recorder,
                );
            }
        }
    }

    walk(
        canon_root,
        main_dir,
        main_file,
        &mut visited,
        &mut ordered,
        recorder,
    );
    ordered
}

fn parse_graphicspaths(tex_sources: &[(String, String, Option<i64>)]) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(re) = re_graphicspath() else {
        return paths;
    };
    for (_, raw, _) in tex_sources {
        let stripped = strip_tex_comments(raw);
        for cap in re.captures_iter(&stripped) {
            if let Some(inner) = cap.get(1) {
                let mut rest = inner.as_str();
                while let Some(open) = rest.find('{') {
                    let (dir_str, end) = balanced_braces(rest, open);
                    let cleaned = dir_str.trim().trim_matches('/');
                    if !cleaned.is_empty() && !cleaned.contains("..") {
                        paths.push(cleaned.to_owned());
                    }
                    if end <= open || end >= rest.len() {
                        break;
                    }
                    rest = &rest[end..];
                }
            }
        }
    }
    paths
}

fn parse_graphicspaths_stripped(stripped_sources: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(re) = re_graphicspath() else {
        return paths;
    };
    for stripped in stripped_sources {
        for cap in re.captures_iter(stripped) {
            if let Some(inner) = cap.get(1) {
                let mut rest = inner.as_str();
                while let Some(open) = rest.find('{') {
                    let (dir_str, end) = balanced_braces(rest, open);
                    let cleaned = dir_str.trim().trim_matches('/');
                    if !cleaned.is_empty() && !cleaned.contains("..") {
                        paths.push(cleaned.to_owned());
                    }
                    if end <= open || end >= rest.len() {
                        break;
                    }
                    rest = &rest[end..];
                }
            }
        }
    }
    paths
}

fn resolve_graphic_asset(
    canon_root: &Path,
    manuscript_dir: &Path,
    graphicspaths: &[String],
    raw_target: &str,
) -> Option<(String, bool)> {
    let cleaned = raw_target.trim().trim_matches('"');
    if cleaned.is_empty()
        || cleaned.starts_with('/')
        || cleaned.contains("..")
        || cleaned.contains('\\')
        || cleaned.starts_with("http://")
        || cleaned.starts_with("https://")
    {
        return None;
    }
    let mut search_bases: Vec<PathBuf> = vec![manuscript_dir.to_path_buf()];
    for gp in graphicspaths {
        search_bases.push(manuscript_dir.join(gp));
    }
    for sub in FIGURE_SUBDIRS {
        search_bases.push(manuscript_dir.join(sub));
    }
    if manuscript_dir != canon_root {
        search_bases.push(canon_root.to_path_buf());
    }

    let has_ext = Path::new(cleaned).extension().is_some();
    for base in search_bases {
        if has_ext {
            let cand = base.join(cleaned);
            if let Some((resolved, _)) = resolve_safe_regular_file(canon_root, &cand) {
                let rel = path_to_posix(canon_root, &resolved)?;
                let ext = resolved
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_default();
                let previewable = PREVIEWABLE_IMAGE_EXTS.contains(&ext.as_str());
                return Some((rel, previewable));
            }
        } else {
            for ext in GRAPHICS_SEARCH_EXTS {
                let cand = base.join(format!("{cleaned}.{ext}"));
                if let Some((resolved, _)) = resolve_safe_regular_file(canon_root, &cand) {
                    let rel = path_to_posix(canon_root, &resolved)?;
                    let previewable = PREVIEWABLE_IMAGE_EXTS.contains(ext);
                    return Some((rel, previewable));
                }
            }
        }
    }
    None
}

/// Record the resolved local inputs that a LaTeX compile reads from
/// `\includegraphics` and standalone figure directories, and return their
/// newest mtime so `pdf_is_stale` reacts to figure-only edits.
fn record_figure_asset_files(
    canon_root: &Path,
    manuscript_dir: &Path,
    sources: &[(String, String, Option<i64>)],
    graphicspaths: &[String],
    recorder: &mut WatchRecorder,
) -> Option<i64> {
    let mut newest = None;
    if let Some(re) = re_includegraphics() {
        for (_, raw, _) in sources {
            let stripped = strip_tex_comments(raw);
            for cap in re.captures_iter(&stripped) {
                let Some(target) = cap.get(1) else {
                    continue;
                };
                if let Some((resolved_rel, _)) = resolve_graphic_asset(
                    canon_root,
                    manuscript_dir,
                    graphicspaths,
                    target.as_str(),
                ) {
                    let path = canon_root.join(&resolved_rel);
                    recorder.record_file(&path);
                    if let Some(mtime) = file_mtime_ms(&path) {
                        newest = Some(newest.map_or(mtime, |current: i64| current.max(mtime)));
                    }
                }
            }
        }
    }
    for (path, _) in collect_standalone_figure_images(canon_root, manuscript_dir, recorder) {
        recorder.record_file(&path);
        if let Some(mtime) = file_mtime_ms(&path) {
            newest = Some(newest.map_or(mtime, |current: i64| current.max(mtime)));
        }
    }
    newest
}

/// Extract the repository-relative `.tex` path compiled by a LaTeX `.log` file
/// from its initial `**<target>` or `(<path>.tex` header line, bounded to 4 KiB.
fn latex_log_target_rel(root: &Path, log_dir: &Path, log_path: &Path) -> Option<String> {
    let bytes = safe_read_file_prefix_inside(root, log_path, 4096)?;
    let header = String::from_utf8_lossy(&bytes);
    let mut raw_target: Option<String> = None;

    for line in header.lines().take(32) {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("**") {
            let cand = rest.trim().trim_matches('"').trim();
            if !cand.is_empty() && !cand.starts_with('\\') && !cand.starts_with('&') {
                raw_target = Some(cand.to_owned());
                break;
            }
        }
    }
    if raw_target.is_none() {
        for line in header.lines().take(32) {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix('(') {
                let tok = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches('"')
                    .trim_end_matches(')');
                let lower = tok.to_ascii_lowercase();
                if lower.ends_with(".tex") || lower.ends_with(".ltx") {
                    raw_target = Some(tok.to_owned());
                    break;
                }
            }
        }
    }

    let target = raw_target?;
    let target_path = Path::new(&target);
    let mut candidates = Vec::new();
    if target_path.is_absolute() {
        candidates.push(target_path.to_path_buf());
    } else {
        candidates.push(log_dir.join(target_path));
        if log_dir != root {
            candidates.push(root.join(target_path));
        }
    }
    let lower = target.to_ascii_lowercase();
    if !lower.ends_with(".tex") && !lower.ends_with(".ltx") {
        let with_ext = format!("{target}.tex");
        let with_ext_path = Path::new(&with_ext);
        if with_ext_path.is_absolute() {
            candidates.push(with_ext_path.to_path_buf());
        } else {
            candidates.push(log_dir.join(with_ext_path));
            if log_dir != root {
                candidates.push(root.join(with_ext_path));
            }
        }
    }
    for cand in candidates {
        if let Some((resolved, _)) = resolve_safe_regular_file(root, &cand) {
            if let Some(rel) = path_to_posix(root, &resolved) {
                return Some(rel);
            }
        }
    }
    None
}

fn find_compiled_artifacts(
    root: &Path,
    main_file: &Path,
    all_pdfs: &[PathBuf],
) -> (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>) {
    let main_dir = main_file.parent().unwrap_or(root);
    let main_rel = path_to_posix(root, main_file);
    let stem = main_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main");

    let mut pdf_path: Option<PathBuf> = None;
    let mut log_path: Option<PathBuf> = None;
    let mut synctex_path: Option<PathBuf> = None;

    let search_dirs: Vec<(PathBuf, bool)> = BUILD_OUTPUT_SUBDIRS
        .iter()
        .flat_map(|sub| {
            let mut v = Vec::new();
            if sub.is_empty() {
                v.push((main_dir.to_path_buf(), true));
                if main_dir != root {
                    v.push((root.to_path_buf(), false));
                }
            } else {
                v.push((main_dir.join(sub), true));
                if main_dir != root {
                    v.push((root.join(sub), false));
                }
            }
            v
        })
        .collect();

    for (dir, is_local) in &search_dirs {
        let cand_log = dir.join(format!("{stem}.log"));
        let log_exists = cand_log.is_file();
        let mut fallback_log_matches = false;
        if !*is_local && log_exists {
            let log_target = latex_log_target_rel(root, dir, &cand_log);
            if main_rel.is_some() && log_target == main_rel {
                fallback_log_matches = true;
            } else if log_target.is_some() {
                // Non-local build directory compiled a different manuscript; never
                // inherit its `.log`, `.pdf`, or `.synctex` artifacts.
                continue;
            }
        }

        if pdf_path.is_none() {
            let cand = dir.join(format!("{stem}.pdf"));
            if cand.is_file() {
                pdf_path = Some(cand);
            }
        }
        if log_path.is_none() && log_exists && (*is_local || fallback_log_matches) {
            log_path = Some(cand_log);
        }
        if synctex_path.is_none() {
            let cand_gz = dir.join(format!("{stem}.synctex.gz"));
            let cand_raw = dir.join(format!("{stem}.synctex"));
            if cand_gz.is_file() {
                synctex_path = Some(cand_gz);
            } else if cand_raw.is_file() {
                synctex_path = Some(cand_raw);
            }
        }
    }

    // Fallback: look for a compiled PDF directly in `main_dir` (not inside figure dirs).
    if pdf_path.is_none() {
        let mut dir_pdfs: Vec<PathBuf> = all_pdfs
            .iter()
            .filter(|p| p.parent() == Some(main_dir))
            .cloned()
            .collect();
        dir_pdfs.sort_by_key(|p| std::cmp::Reverse(file_mtime_ms(p).unwrap_or(0)));
        if let Some(first) = dir_pdfs.into_iter().next() {
            pdf_path = Some(first);
        }
    }

    (pdf_path, log_path, synctex_path)
}

fn load_synctex(root: &Path, path: &Path) -> Option<ParsedSyncTex> {
    let bytes = safe_read_file_inside(root, path)?;
    let raw_text = if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
    {
        let decoder = GzDecoder::new(bytes.as_slice());
        let mut out = Vec::new();
        let mut limited = decoder.take((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64);
        limited.read_to_end(&mut out).ok()?;
        if out.len() > MAX_SYNCTEX_DECOMPRESSED_BYTES {
            return None;
        }
        String::from_utf8_lossy(&out).into_owned()
    } else {
        if bytes.len() > MAX_SYNCTEX_DECOMPRESSED_BYTES {
            return None;
        }
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Some(parse_synctex_struct(&raw_text))
}

fn synctex_page_hint(
    synctex: Option<&ParsedSyncTex>,
    source_file: &str,
    line: usize,
) -> Option<usize> {
    let parsed = synctex?;
    let tags = parsed.tags_for_label(source_file);
    let page = parsed.page_for_line(&tags, line as i64)?;
    usize::try_from(page).ok().filter(|&p| p > 0)
}

fn estimate_page_hint(word_offset: usize, total_words: usize, total_pages: usize) -> Option<usize> {
    if total_pages == 0 {
        return None;
    }
    if total_pages == 1 || total_words == 0 {
        return Some(1);
    }
    let ratio = (word_offset as f64) / (total_words as f64);
    let est = (ratio * (total_pages as f64)).floor() as usize + 1;
    Some(est.clamp(1, total_pages))
}

fn section_level_from_cmd(cmd: &str) -> usize {
    match cmd {
        "chapter" => 1,
        "section" => 1,
        "subsection" => 2,
        "subsubsection" => 3,
        _ => 2,
    }
}

fn extract_sections_and_word_spans(
    sources: &[(String, String, Option<i64>)],
    synctex: Option<&ParsedSyncTex>,
    total_pages: usize,
) -> (Vec<PaperSectionItem>, usize) {
    struct RawSection {
        level: usize,
        title: String,
        anchor: String,
        source_file: String,
        line: usize,
        body_prose: String,
        word_offset: usize,
        word_count: usize,
    }

    let mut raw_sections: Vec<RawSection> = Vec::new();
    let mut cumulative_words = 0usize;

    for (rel, raw, _) in sources {
        let stripped = strip_tex_comments(raw);
        let headings: Vec<_> = section_headings(&stripped).collect();

        if headings.is_empty() {
            cumulative_words += count_words(&clean_latex_prose(&stripped));
            continue;
        }

        if let Some(first) = headings.first() {
            cumulative_words += count_words(&clean_latex_prose(&stripped[..first.span.start]));
        }
        for (idx, heading) in headings.iter().enumerate() {
            let line_no = usize::try_from(heading.line).unwrap_or(1).max(1);
            let end = headings
                .get(idx + 1)
                .map_or(stripped.len(), |next| next.span.start);
            let body = stripped.get(heading.span.end..end).unwrap_or_default();
            let heading_window = body.lines().take(4).collect::<Vec<_>>().join("\n");
            let label = re_label_cmd()
                .and_then(|re| re.captures(&heading_window))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .filter(|s| !s.is_empty());

            let clean_title = clean_latex_prose(&heading.title);
            // Floats have their own gallery. A tabular preamble or graphics path
            // is not a useful first sentence for the section.
            let mut prose = String::new();
            let mut cursor = 0;
            for (_, span, _) in iter_latex_environments(body, FLOAT_ENVS) {
                prose.push_str(&body[cursor..span.start]);
                prose.push(' ');
                cursor = span.end;
            }
            prose.push_str(&body[cursor..]);
            let clean_body = clean_latex_prose(&prose);
            let wc = count_words(&clean_body);
            let anchor = label.unwrap_or_else(|| {
                let slug = slugify_anchor(&clean_title);
                if slug.is_empty() {
                    format!("sec-{}", raw_sections.len() + 1)
                } else {
                    slug
                }
            });

            raw_sections.push(RawSection {
                level: section_level_from_cmd(&heading.kind),
                title: clean_title,
                anchor,
                source_file: rel.clone(),
                line: line_no,
                body_prose: clean_body,
                word_offset: cumulative_words,
                word_count: wc,
            });
            cumulative_words += wc;
        }
    }

    let total_words = cumulative_words.max(1);
    let mut major = 0usize;
    let mut minor = 0usize;
    let mut subminor = 0usize;
    let mut out = Vec::with_capacity(raw_sections.len());

    for (idx, sec) in raw_sections.into_iter().enumerate() {
        let number = match sec.level {
            1 => {
                major += 1;
                minor = 0;
                subminor = 0;
                format!("{major}")
            }
            2 => {
                if major == 0 {
                    major = 1;
                }
                minor += 1;
                subminor = 0;
                format!("{major}.{minor}")
            }
            _ => {
                if major == 0 {
                    major = 1;
                }
                if minor == 0 {
                    minor = 1;
                }
                subminor += 1;
                format!("{major}.{minor}.{subminor}")
            }
        };
        let page_hint = synctex_page_hint(synctex, &sec.source_file, sec.line)
            .or_else(|| estimate_page_hint(sec.word_offset, total_words, total_pages));
        out.push(PaperSectionItem {
            index: idx + 1,
            level: sec.level,
            number,
            title: sec.title,
            summary: first_sentences(&sec.body_prose, 2),
            anchor: sec.anchor,
            source_file: sec.source_file,
            line: sec.line,
            page_hint,
            word_count: sec.word_count,
        });
    }

    (out, cumulative_words)
}

fn enclosing_section_title(
    sections: &[PaperSectionItem],
    source_file: &str,
    line: usize,
) -> String {
    let mut best: Option<&PaperSectionItem> = None;
    for sec in sections {
        if sec.source_file == source_file && sec.line <= line {
            best = Some(sec);
        }
    }
    best.map(|s| s.title.clone()).unwrap_or_default()
}

fn collect_standalone_figure_images(
    canon_root: &Path,
    manuscript_dir: &Path,
    recorder: &mut WatchRecorder,
) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for sub in FIGURE_SUBDIRS {
        let fig_dir = manuscript_dir.join(sub);
        let Ok(entries) = fs::read_dir(&fig_dir) else {
            continue;
        };
        recorder.record_dir(&fig_dir);
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| {
                e.file_type()
                    .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
            })
            .map(|e| e.path())
            .collect();
        paths.sort();
        for p in paths {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if !PREVIEWABLE_IMAGE_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let Some((resolved, _)) = resolve_safe_regular_file(canon_root, &p) else {
                continue;
            };
            let Some(rel) = path_to_posix(canon_root, &resolved) else {
                continue;
            };
            out.push((p, rel));
        }
    }
    out
}

fn count_figures_and_tables_summary(
    canon_root: &Path,
    manuscript_dir: &Path,
    stripped_sources: &[String],
    graphicspaths: &[String],
    recorder: &mut WatchRecorder,
) -> (usize, usize) {
    let standalone = collect_standalone_figure_images(canon_root, manuscript_dir, recorder);
    let need_ref_dedup = !standalone.is_empty();
    let mut referenced_assets: HashSet<String> = HashSet::new();
    let mut fig_count = 0usize;
    let mut tab_count = 0usize;
    let re_img = if need_ref_dedup {
        re_includegraphics()
    } else {
        None
    };

    for stripped in stripped_sources {
        for (env_name, _, body) in iter_latex_environments(stripped, FLOAT_ENVS) {
            if env_name.contains("table") {
                tab_count += 1;
            } else {
                fig_count += 1;
            }
            if let Some(re_img) = re_img {
                if let Some(target) = re_img.captures(body).and_then(|c| c.get(1)) {
                    if let Some((resolved_rel, _)) = resolve_graphic_asset(
                        canon_root,
                        manuscript_dir,
                        graphicspaths,
                        target.as_str(),
                    ) {
                        referenced_assets.insert(resolved_rel);
                    }
                }
            }
        }
    }
    for (_, rel) in standalone {
        if referenced_assets.insert(rel) {
            fig_count += 1;
        }
    }
    (fig_count, tab_count)
}

#[allow(clippy::too_many_arguments)]
fn extract_figures_and_tables(
    canon_root: &Path,
    manuscript_dir: &Path,
    sources: &[(String, String, Option<i64>)],
    sections: &[PaperSectionItem],
    graphicspaths: &[String],
    asset_url_prefix: &str,
    synctex: Option<&ParsedSyncTex>,
    total_pages: usize,
    recorder: &mut WatchRecorder,
) -> Vec<PaperVisualAsset> {
    let mut visuals = Vec::new();
    let mut fig_idx = 0usize;
    let mut tab_idx = 0usize;
    let mut referenced_assets: HashSet<String> = HashSet::new();

    let total_files = sources.len().max(1);
    for (file_idx, (rel, raw, _)) in sources.iter().enumerate() {
        let stripped = strip_tex_comments(raw);
        let total_bytes = stripped.len().max(1);
        for (env_name, span, body) in iter_latex_environments(&stripped, FLOAT_ENVS) {
            let start_byte = span.start;
            let is_table = env_name.contains("table");
            let kind = if is_table { "table" } else { "figure" };
            let ordinal = if is_table {
                tab_idx += 1;
                tab_idx
            } else {
                fig_idx += 1;
                fig_idx
            };
            let line = line_number_at_byte(&stripped, start_byte);
            let caption = extract_braced_command_arg(body, "\\caption")
                .map(|c| clean_latex_prose(&c))
                .unwrap_or_default();
            let label = re_label_cmd()
                .and_then(|re| re.captures(body))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .unwrap_or_default();

            let mut asset_rel: Option<String> = None;
            let mut previewable = false;
            if let Some(re_img) = re_includegraphics() {
                if let Some(img_cap) = re_img.captures(body) {
                    if let Some(target) = img_cap.get(1) {
                        if let Some((resolved_rel, is_prev)) = resolve_graphic_asset(
                            canon_root,
                            manuscript_dir,
                            graphicspaths,
                            target.as_str(),
                        ) {
                            referenced_assets.insert(resolved_rel.clone());
                            asset_rel = Some(resolved_rel);
                            previewable = is_prev;
                        }
                    }
                }
            }
            let file_url = asset_rel
                .as_deref()
                .map(|r| build_asset_url(asset_url_prefix, r));
            let section = enclosing_section_title(sections, rel, line);
            let approx_pos = (file_idx * 1000) + ((start_byte * 1000) / total_bytes);
            let page_hint = synctex_page_hint(synctex, rel, line)
                .or_else(|| estimate_page_hint(approx_pos, total_files * 1000, total_pages));

            visuals.push(PaperVisualAsset {
                kind: kind.to_owned(),
                index: ordinal,
                label,
                caption,
                section,
                asset_rel_path: asset_rel,
                file_url,
                previewable,
                source_file: rel.clone(),
                line: Some(line),
                page_hint,
            });
        }
    }

    // Also surface standalone figure images in `figures/` / `figs/` directories that were
    // generated by agents/scripts even before being wired into `\includegraphics`.
    for (p, rel) in collect_standalone_figure_images(canon_root, manuscript_dir, recorder) {
        if !referenced_assets.insert(rel.clone()) {
            continue;
        }
        fig_idx += 1;
        let stem = p
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("figure")
            .replace(['_', '-'], " ");
        visuals.push(PaperVisualAsset {
            kind: "figure".to_owned(),
            index: fig_idx,
            label: String::new(),
            caption: stem,
            section: String::new(),
            file_url: Some(build_asset_url(asset_url_prefix, &rel)),
            asset_rel_path: Some(rel.clone()),
            previewable: true,
            source_file: rel,
            line: None,
            page_hint: None,
        });
    }

    visuals
}

fn count_unique_citations(stripped_sources: &[String]) -> usize {
    let mut cited_keys = HashSet::new();
    if let Some(re_cite) = re_cite_cmd() {
        for stripped in stripped_sources {
            for cap in re_cite.captures_iter(stripped) {
                if let Some(keys) = cap.get(1) {
                    for k in keys.as_str().split(',') {
                        let clean = k.trim();
                        if !clean.is_empty() {
                            cited_keys.insert(clean.to_owned());
                        }
                    }
                }
            }
        }
    }
    cited_keys.len()
}

fn collect_bibliography_and_citations(
    root: &Path,
    manuscript_dir: &Path,
    sources: &[(String, String, Option<i64>)],
    all_bibs: &[PathBuf],
) -> (usize, usize, Vec<(String, String)>) {
    let mut cited_keys = HashSet::new();
    let mut declared_bibs: Vec<PathBuf> = Vec::new();
    let mut seen_bibs: HashSet<PathBuf> = HashSet::new();

    for (_, raw, _) in sources {
        let stripped = strip_tex_comments(raw);
        if let Some(re_cite) = re_cite_cmd() {
            for cap in re_cite.captures_iter(&stripped) {
                if let Some(keys) = cap.get(1) {
                    for k in keys.as_str().split(',') {
                        let clean = k.trim();
                        if !clean.is_empty() {
                            cited_keys.insert(clean.to_owned());
                        }
                    }
                }
            }
        }
        if let Some(re_bib) = re_bib_cmd() {
            for cap in re_bib.captures_iter(&stripped) {
                if let Some(refs) = cap.get(1) {
                    for b in refs.as_str().split(',') {
                        let clean = b.trim();
                        if clean.is_empty() || clean.contains("..") {
                            continue;
                        }
                        let with_ext = if clean.to_ascii_lowercase().ends_with(".bib") {
                            clean.to_owned()
                        } else {
                            format!("{clean}.bib")
                        };
                        for cand in [manuscript_dir.join(&with_ext), root.join(&with_ext)] {
                            if let Some((resolved, _)) = resolve_safe_regular_file(root, &cand) {
                                if seen_bibs.insert(resolved.clone()) {
                                    declared_bibs.push(resolved);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    if declared_bibs.is_empty() {
        for bib in all_bibs {
            if bib.starts_with(manuscript_dir) {
                if let Some((resolved, _)) = resolve_safe_regular_file(root, bib) {
                    if seen_bibs.insert(resolved.clone()) {
                        declared_bibs.push(resolved);
                    }
                }
            }
        }
    }

    let mut bib_texts: Vec<(String, String)> = Vec::new();
    let mut bib_entry_keys = HashSet::new();
    for bib_path in declared_bibs {
        if let Some(bytes) = safe_read_file_inside(root, &bib_path) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let (entries, _) = parse_bib_entries(&text, MAX_BIB_ENTRIES);
            for entry in entries {
                bib_entry_keys.insert(entry.key);
            }
            let rel = path_to_posix(root, &bib_path).unwrap_or_default();
            bib_texts.push((rel, text));
        }
    }

    (cited_keys.len(), bib_entry_keys.len(), bib_texts)
}

struct ParsedReviewReceipts {
    review_score: Option<String>,
    review_venue: Option<String>,
    review_summary: Option<String>,
    review_decision: Option<String>,
    issues: Vec<PaperCheckIssue>,
    has_local_review_venue: bool,
    has_local_review_issues: bool,
}

fn extract_cached_review_fields(
    cached: &CachedReviewHint,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<PaperCheckIssue>,
) {
    let extracted = extract_review_values(&cached.review_body, "");
    let score = extracted
        .get("rating")
        .or_else(|| extracted.get("overall"))
        .or_else(|| extracted.get("recommendation"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let summary = extracted
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| first_sentences(s, 2));
    let mut weakness_issues = Vec::new();
    if let Some(weaknesses) = extracted.get("weaknesses").and_then(Value::as_str) {
        for line in weaknesses.lines() {
            let clean = line.trim().trim_start_matches(['-', '*', '•', ' ']).trim();
            if clean.len() >= 12 {
                weakness_issues.push(PaperCheckIssue {
                    severity: "warning".to_owned(),
                    code: "review_weakness".to_owned(),
                    message: clean.to_owned(),
                    source_file: String::new(),
                    line: None,
                    page_hint: None,
                    source: "paper_review".to_owned(),
                });
            }
        }
    }
    (score, cached.venue.clone(), summary, weakness_issues)
}

fn local_receipts(files: &[PathBuf], dir: &Path, count: usize, siblings: usize) -> Vec<PathBuf> {
    if count == 1 {
        return files.to_vec();
    }
    if siblings != 1 {
        return Vec::new();
    }
    let tofu = dir.join(".tofu");
    files
        .iter()
        .filter(|p| p.parent() == Some(dir) || p.starts_with(&tofu))
        .cloned()
        .collect()
}

fn parse_review_receipts(
    root: &Path,
    review_files: &[PathBuf],
    cached_review: Option<&CachedReviewHint>,
) -> ParsedReviewReceipts {
    let mut review_score: Option<String> = None;
    let mut review_venue: Option<String> = None;
    let mut review_summary: Option<String> = None;
    let mut review_decision: Option<String> = None;
    let mut issues: Vec<PaperCheckIssue> = Vec::new();

    // 1. Check persisted project receipt files (`.tofu/paper_review.json`, `paper_review.md`, etc.)
    for file in review_files {
        let Some(bytes) = safe_read_file_inside(root, file) else {
            continue;
        };
        let rel = path_to_posix(root, file).unwrap_or_default();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if rel.to_ascii_lowercase().ends_with(".json") {
            if let Ok(val) = serde_json::from_str::<Value>(&text) {
                if review_score.is_none() {
                    review_score = val
                        .get("overall_rating")
                        .or_else(|| val.get("score"))
                        .or_else(|| val.get("rating"))
                        .or_else(|| val.get("recommendation"))
                        .and_then(|v| match v {
                            Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                            Value::Number(n) => Some(n.to_string()),
                            _ => None,
                        });
                }
                if review_venue.is_none() {
                    review_venue = val
                        .get("venue")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                }
                if review_summary.is_none() {
                    review_summary = val
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| first_sentences(s, 2));
                }
                if review_decision.is_none() {
                    review_decision = val
                        .get("decision")
                        .or_else(|| val.get("recommendation"))
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty());
                }
                for key in ["blockers", "issues", "weaknesses", "rows"] {
                    if let Some(arr) = val.get(key).and_then(Value::as_array) {
                        for item in arr {
                            if let Some(msg) = item.as_str() {
                                let clean = msg.trim();
                                if !clean.is_empty() {
                                    issues.push(PaperCheckIssue {
                                        severity: if key == "blockers" {
                                            "error".to_owned()
                                        } else {
                                            "warning".to_owned()
                                        },
                                        code: "paper_review".to_owned(),
                                        message: clean.to_owned(),
                                        source_file: rel.clone(),
                                        line: None,
                                        page_hint: None,
                                        source: "paper_review".to_owned(),
                                    });
                                }
                            } else if let Some(obj) = item.as_object() {
                                let msg = obj
                                    .get("message")
                                    .or_else(|| obj.get("text"))
                                    .or_else(|| obj.get("description"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim();
                                if msg.is_empty() {
                                    continue;
                                }
                                let sev = obj.get("severity").and_then(Value::as_str).unwrap_or(
                                    if key == "blockers" {
                                        "error"
                                    } else {
                                        "warning"
                                    },
                                );
                                let code = obj
                                    .get("code")
                                    .or_else(|| obj.get("rule"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("paper_review");
                                let src_file = obj
                                    .get("file")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(&rel);
                                let line = obj
                                    .get("line")
                                    .and_then(Value::as_u64)
                                    .and_then(|n| usize::try_from(n).ok());
                                issues.push(PaperCheckIssue {
                                    severity: sev.to_ascii_lowercase(),
                                    code: code.to_owned(),
                                    message: msg.to_owned(),
                                    source_file: src_file.to_owned(),
                                    line,
                                    page_hint: None,
                                    source: if rel.contains("check") {
                                        "paper_check".to_owned()
                                    } else {
                                        "paper_review".to_owned()
                                    },
                                });
                            }
                        }
                    }
                }
            }
        } else {
            // Markdown peer review report: extract scorecard via `tofu_paper::review`.
            let extracted = extract_review_values(&text, "");
            if review_score.is_none() {
                review_score = extracted
                    .get("rating")
                    .or_else(|| extracted.get("overall"))
                    .or_else(|| extracted.get("recommendation"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
            }
            if review_summary.is_none() {
                review_summary = extracted
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| first_sentences(s, 2));
            }
            if let Some(weaknesses) = extracted.get("weaknesses").and_then(Value::as_str) {
                for line in weaknesses.lines() {
                    let clean = line.trim().trim_start_matches(['-', '*', '•', ' ']).trim();
                    if clean.len() >= 12 {
                        issues.push(PaperCheckIssue {
                            severity: "warning".to_owned(),
                            code: "review_weakness".to_owned(),
                            message: clean.to_owned(),
                            source_file: rel.clone(),
                            line: None,
                            page_hint: None,
                            source: "paper_review".to_owned(),
                        });
                    }
                }
            }
        }
    }

    let has_local_review_venue = review_venue.is_some();
    let has_local_review_issues = !issues.is_empty();

    // 2. Merge optional cached Paper Mode peer review from storage.
    if let Some(cached) = cached_review {
        let (cached_score, cached_venue, cached_summary, cached_issues) =
            extract_cached_review_fields(cached);
        if review_score.is_none() {
            review_score = cached_score;
        }
        if review_venue.is_none() {
            review_venue = cached_venue;
        }
        if review_summary.is_none() {
            review_summary = cached_summary;
        }
        if review_decision.is_none() {
            review_decision = extract_review_values(&cached.review_body, "")
                .get("recommendation")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty());
        }
        if issues.is_empty() {
            issues.extend(cached_issues);
        }
    }

    ParsedReviewReceipts {
        review_score,
        review_venue,
        review_summary,
        review_decision,
        issues,
        has_local_review_venue,
        has_local_review_issues,
    }
}

fn is_manuscript_relevant_path(rel: &str) -> bool {
    if rel.is_empty() || rel.ends_with('/') {
        return false;
    }
    let lower = rel.to_ascii_lowercase();
    if lower.ends_with(".log")
        || lower.ends_with(".aux")
        || lower.ends_with(".out")
        || lower.ends_with(".fls")
        || lower.ends_with(".fdb_latexmk")
    {
        return false;
    }
    lower.ends_with(".tex")
        || lower.ends_with(".ltx")
        || lower.ends_with(".bib")
        || lower.ends_with(".pdf")
        || lower.ends_with(".sty")
        || lower.ends_with(".cls")
        || lower.ends_with(".png")
        || lower.ends_with(".svg")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.contains("figure")
        || lower.contains("fig/")
        || lower.contains("figs/")
        || lower.contains("section")
        || lower.contains("paper")
        || lower.contains("manuscript")
}

#[derive(Clone, Debug)]
struct GitRepoSnapshot {
    changed: Vec<(String, &'static str, Option<i64>)>,
    recent_commits: Vec<PaperRecentCommit>,
    status_digest: Option<[u8; 32]>,
}

fn capture_git_repo_snapshot(
    root: &Path,
    untracked_relevant: &[String],
) -> Option<GitRepoSnapshot> {
    if !root.join(".git").exists() {
        return None;
    }
    let (status_stdout, log_out) = std::thread::scope(|s| {
        let log_handle = s.spawn(|| {
            run_git_readonly(
                root,
                &[
                    "log",
                    "-n",
                    "6",
                    "--date=unix",
                    "--name-only",
                    "--pretty=format:COMMIT%x1f%h%x1f%ct%x1f%s",
                ],
            )
        });
        let status = git_tracked_status_stdout(root);
        let log = log_handle.join().ok().flatten();
        (status, log)
    });

    let mut changed = Vec::new();
    let mut seen_changed = HashSet::new();
    let status_digest = status_stdout
        .as_ref()
        .map(|bytes| Sha256::digest(bytes).into());
    if let Some(status_bytes) = status_stdout {
        let text = String::from_utf8_lossy(&status_bytes);
        for line in text.lines() {
            if line.len() < 4 || !line.is_char_boundary(2) || !line.is_char_boundary(3) {
                continue;
            }
            let code = line[..2].trim();
            let raw_path = line[3..].trim();
            let rel = raw_path
                .rsplit(" -> ")
                .next()
                .unwrap_or(raw_path)
                .trim_matches('"')
                .to_owned();
            if !is_manuscript_relevant_path(&rel) || !seen_changed.insert(rel.clone()) {
                continue;
            }
            let status = match code {
                "??" | "A" => "added",
                "D" => "deleted",
                _ => "modified",
            };
            let mtime = file_mtime_ms(&root.join(&rel));
            changed.push((rel, status, mtime));
        }
    }
    for rel in untracked_relevant {
        if !is_manuscript_relevant_path(rel) || !seen_changed.insert(rel.clone()) {
            continue;
        }
        let mtime = file_mtime_ms(&root.join(rel));
        changed.push((rel.clone(), "added", mtime));
    }

    // Prefer editable LaTeX/BibTeX sources ahead of compiled/binary artifacts.
    changed.sort_by_key(|(rel, _, _)| {
        let lower = rel.to_ascii_lowercase();
        if lower.ends_with(".tex") || lower.ends_with(".ltx") {
            0u8
        } else if lower.ends_with(".bib") || lower.ends_with(".sty") || lower.ends_with(".cls") {
            1u8
        } else if lower.ends_with(".pdf") {
            2u8
        } else {
            3u8
        }
    });

    let mut recent_commits: Vec<PaperRecentCommit> = Vec::new();
    if let Some(log_out) = log_out {
        if log_out.status.success() {
            let text = String::from_utf8_lossy(&log_out.stdout);
            let mut current: Option<PaperRecentCommit> = None;
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("COMMIT\x1f") {
                    if let Some(commit) = current.take() {
                        if !commit.files.is_empty() {
                            recent_commits.push(commit);
                        }
                    }
                    let mut parts = rest.splitn(3, '\x1f');
                    let sha = parts.next().unwrap_or("").to_owned();
                    let ts_ms = parts
                        .next()
                        .and_then(|s| s.parse::<i64>().ok())
                        .map(|sec| sec.saturating_mul(1000));
                    let summary = parts.next().unwrap_or("").trim().to_owned();
                    current = Some(PaperRecentCommit {
                        sha,
                        summary,
                        timestamp_ms: ts_ms,
                        files: Vec::new(),
                    });
                } else {
                    let trimmed = line.trim();
                    if !trimmed.is_empty() && is_manuscript_relevant_path(trimmed) {
                        if let Some(ref mut commit) = current {
                            commit.files.push(trimmed.to_owned());
                        }
                    }
                }
            }
            if let Some(commit) = current.take() {
                if !commit.files.is_empty() {
                    recent_commits.push(commit);
                }
            }
        }
    }

    Some(GitRepoSnapshot {
        changed,
        recent_commits,
        status_digest,
    })
}

fn collect_recent_changes(
    git_snapshot: Option<&GitRepoSnapshot>,
    sources: &[(String, String, Option<i64>)],
    sections: &[PaperSectionItem],
) -> PaperRecentChanges {
    let sections_by_file: HashMap<&str, Vec<&str>> = {
        let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
        for sec in sections {
            if sec.level == 1 {
                map.entry(sec.source_file.as_str())
                    .or_default()
                    .push(sec.title.as_str());
            }
        }
        map
    };

    if let Some(snap) = git_snapshot {
        let changed_files: Vec<PaperChangedFile> = snap
            .changed
            .iter()
            .map(|(rel, status, mtime)| PaperChangedFile {
                path: rel.clone(),
                status: (*status).to_owned(),
                section_hints: sections_by_file
                    .get(rel.as_str())
                    .map(|v| v.iter().map(|s| (*s).to_owned()).collect())
                    .unwrap_or_default(),
                modified_at_ms: *mtime,
            })
            .collect();

        let summary = if !changed_files.is_empty() {
            let names: Vec<&str> = changed_files
                .iter()
                .map(|f| f.path.as_str())
                .take(3)
                .collect();
            format!("Working tree edits in {}", names.join(", "))
        } else if let Some(first_commit) = snap.recent_commits.first() {
            format!("{} ({})", first_commit.summary, first_commit.sha)
        } else {
            String::new()
        };

        return PaperRecentChanges {
            is_git_repo: true,
            summary,
            changed_files,
            recent_commits: snap.recent_commits.clone(),
        };
    }

    // Non-git fallback: sort manuscript source files by newest mtime.
    let mut by_mtime: Vec<(&str, i64)> = sources
        .iter()
        .filter_map(|(rel, _, mtime)| mtime.map(|m| (rel.as_str(), m)))
        .collect();
    by_mtime.sort_by_key(|&(_, m)| std::cmp::Reverse(m));
    let changed_files: Vec<PaperChangedFile> = by_mtime
        .into_iter()
        .take(5)
        .map(|(rel, mtime)| PaperChangedFile {
            path: rel.to_owned(),
            status: "updated".to_owned(),
            section_hints: sections_by_file
                .get(rel)
                .map(|v| v.iter().map(|s| (*s).to_owned()).collect())
                .unwrap_or_default(),
            modified_at_ms: Some(mtime),
        })
        .collect();
    let summary = changed_files
        .first()
        .map(|f| f.path.clone())
        .unwrap_or_default();

    PaperRecentChanges {
        is_git_repo: false,
        summary,
        changed_files,
        recent_commits: Vec::new(),
    }
}

fn extract_contribution_bullets(
    sources: &[(String, String, Option<i64>)],
    abstract_text: &str,
) -> Vec<String> {
    let mut bullets = Vec::new();
    // Look for an itemize/enumerate inside Introduction or near "contribution"
    for (_, raw, _) in sources {
        let stripped = strip_tex_comments(raw);
        let lower = stripped.to_ascii_lowercase();
        if let Some(pos) = lower.find("contribution") {
            let end =
                tofu_bytes_util::floor_char_boundary(&stripped, stripped.len().min(pos + 6000));
            let window = &stripped[pos..end];
            if let Some((_, _, body)) = iter_latex_environments(window, &["itemize", "enumerate"])
                .into_iter()
                .next()
            {
                if let Some(re_item) = re_item_cmd() {
                    for item in re_item.split(body).skip(1) {
                        let clean = first_sentences(&clean_latex_prose(item), 1);
                        if clean.len() >= 12 {
                            bullets.push(clean);
                        }
                    }
                }
            }
            if !bullets.is_empty() {
                break;
            }
        }
    }
    if bullets.is_empty() && !abstract_text.is_empty() {
        // Fallback: split abstract sentences that highlight thesis / method / results.
        let mut start = 0;
        for end in sentence_ends(abstract_text).chain(std::iter::once(abstract_text.len())) {
            let sentence = abstract_text[start..end].trim();
            start = end;
            if sentence.len() >= 20 {
                bullets.push(sentence.to_owned());
            }
            if bullets.len() >= 3 {
                break;
            }
        }
    }
    bullets
}

fn match_section_by_keywords<'a>(
    sections: &'a [PaperSectionItem],
    keywords: &[&str],
) -> Option<&'a PaperSectionItem> {
    sections
        .iter()
        .find(|s| {
            s.level == 1 && {
                let lower = s.title.to_ascii_lowercase();
                keywords.iter().any(|kw| lower.contains(kw))
            }
        })
        .or_else(|| {
            sections.iter().find(|s| {
                let lower = s.title.to_ascii_lowercase();
                keywords.iter().any(|kw| lower.contains(kw))
            })
        })
}

#[allow(clippy::too_many_arguments)]
fn build_reading_guide(
    main_tex_rel: &str,
    abstract_text: &str,
    sources: &[(String, String, Option<i64>)],
    sections: &[PaperSectionItem],
    figures: &[PaperVisualAsset],
    check_health: &PaperCheckHealth,
    recent_changes: &PaperRecentChanges,
    total_pages: usize,
) -> Vec<ReadingGuideStep> {
    let intro_sec = match_section_by_keywords(
        sections,
        &["introduction", "overview", "background", "引言", "介绍"],
    )
    .or_else(|| sections.first());

    let method_sec = match_section_by_keywords(
        sections,
        &[
            "method",
            "approach",
            "framework",
            "architecture",
            "model",
            "design",
            "algorithm",
            "formulation",
            "methodology",
            "proposed",
            "方法",
            "模型",
            "架构",
            "设计",
        ],
    );

    // A theory paper can end with analysis, conclusions or acknowledgments
    // without reporting an experiment. Only anchor this step to results
    // sections or an actual table, never an arbitrary final section.
    let results_sec = match_section_by_keywords(
        sections,
        &[
            "experiment",
            "evaluation",
            "result",
            "empirical",
            "benchmark",
            "ablation",
            "实验",
            "评测",
            "结果",
            "消融",
        ],
    );

    // Step 1: Problem & Contributions (Abstract TL;DR)
    let claims = extract_contribution_bullets(sources, abstract_text);
    let step1_summary = if !abstract_text.is_empty() {
        first_sentences(abstract_text, 2)
    } else if let Some(intro) = intro_sec {
        intro.summary.clone()
    } else {
        String::new()
    };
    let abstract_location = sources
        .iter()
        .find_map(|(path, raw, _)| {
            let stripped = strip_tex_comments(raw);
            let span = re_abstract_env()?.find(&stripped)?;
            Some((path, line_number_at_byte(&stripped, span.start())))
        })
        .filter(|_| !abstract_text.is_empty());
    let intro_sec = intro_sec.filter(|_| abstract_location.is_none());
    let step1 = ReadingGuideStep {
        step: 1,
        id: "problem_and_claims".to_owned(),
        title: "Core Problem & Contributions".to_owned(),
        summary: step1_summary,
        bullets: claims,
        section_anchor: intro_sec
            .map(|s| s.anchor.clone())
            .unwrap_or_else(|| "abstract".to_owned()),
        section_title: intro_sec
            .map(|s| s.title.clone())
            .unwrap_or_else(|| "Abstract".to_owned()),
        source_file: abstract_location
            .map(|(path, _)| path.clone())
            .or_else(|| intro_sec.map(|s| s.source_file.clone()))
            .unwrap_or_else(|| main_tex_rel.to_owned()),
        line: abstract_location
            .map(|(_, line)| line)
            .or_else(|| intro_sec.map(|s| s.line)),
        page_hint: if total_pages > 0 { Some(1) } else { None },
        asset_urls: Vec::new(),
        status: if abstract_text.is_empty() && intro_sec.is_none() {
            "empty".to_owned()
        } else {
            "ready".to_owned()
        },
    };

    // Step 2: Core Method & Hero Figures
    let hero_figures: Vec<&PaperVisualAsset> =
        figures.iter().filter(|f| f.kind == "figure").collect();
    let method_bullets: Vec<String> = {
        let mut items = Vec::new();
        if let Some(m) = method_sec {
            for sub in sections
                .iter()
                .filter(|s| s.level == 2 && s.number.starts_with(&format!("{}.", m.number)))
            {
                items.push(format!("{} {}", sub.number, sub.title));
            }
        }
        for fig in hero_figures.iter().take(3) {
            let cap = if fig.caption.is_empty() {
                fig.asset_rel_path.clone().unwrap_or_default()
            } else {
                first_sentences(&fig.caption, 1)
            };
            if !cap.is_empty() {
                items.push(format!("Fig. {}: {cap}", fig.index));
            }
        }
        items
    };
    let hero_asset_urls: Vec<String> = hero_figures
        .iter()
        .filter(|f| f.previewable)
        .filter_map(|f| f.file_url.clone())
        .take(3)
        .collect();
    let step2 = ReadingGuideStep {
        step: 2,
        id: "method_and_figures".to_owned(),
        title: "Core Method & Hero Figures".to_owned(),
        summary: method_sec
            .map(|s| {
                if !s.summary.is_empty() {
                    s.summary.clone()
                } else {
                    format!("{} {}", s.number, s.title)
                }
            })
            .or_else(|| hero_figures.first().map(|f| first_sentences(&f.caption, 2)))
            .unwrap_or_default(),
        bullets: method_bullets,
        section_anchor: method_sec
            .map(|s| s.anchor.clone())
            .unwrap_or_else(|| "method".to_owned()),
        section_title: method_sec.map(|s| s.title.clone()).unwrap_or_default(),
        source_file: method_sec
            .map(|s| s.source_file.clone())
            .or_else(|| hero_figures.first().map(|f| f.source_file.clone()))
            .unwrap_or_else(|| main_tex_rel.to_owned()),
        line: method_sec
            .map(|s| s.line)
            .or_else(|| hero_figures.first().and_then(|f| f.line)),
        page_hint: method_sec
            .and_then(|s| s.page_hint)
            .or_else(|| hero_figures.first().and_then(|f| f.page_hint)),
        asset_urls: hero_asset_urls,
        status: if method_sec.is_none() && hero_figures.is_empty() {
            "empty".to_owned()
        } else {
            "ready".to_owned()
        },
    };

    // Step 3: Main Results & Tables
    let tables: Vec<&PaperVisualAsset> = figures.iter().filter(|f| f.kind == "table").collect();
    let results_bullets: Vec<String> = {
        let mut items = Vec::new();
        for tab in tables.iter().take(3) {
            if !tab.caption.is_empty() {
                items.push(format!(
                    "Table {}: {}",
                    tab.index,
                    first_sentences(&tab.caption, 1)
                ));
            }
        }
        if let Some(r) = results_sec {
            for sub in sections
                .iter()
                .filter(|s| s.level == 2 && s.number.starts_with(&format!("{}.", r.number)))
            {
                items.push(format!("{} {}", sub.number, sub.title));
            }
        }
        items
    };
    let step3 = ReadingGuideStep {
        step: 3,
        id: "results_and_tables".to_owned(),
        title: "Main Results & Tables".to_owned(),
        summary: results_sec
            .map(|s| {
                if !s.summary.is_empty() {
                    s.summary.clone()
                } else {
                    format!("{} {}", s.number, s.title)
                }
            })
            .or_else(|| tables.first().map(|t| first_sentences(&t.caption, 2)))
            .unwrap_or_default(),
        bullets: results_bullets,
        section_anchor: results_sec
            .map(|s| s.anchor.clone())
            .unwrap_or_else(|| "results".to_owned()),
        section_title: results_sec.map(|s| s.title.clone()).unwrap_or_default(),
        source_file: results_sec
            .map(|s| s.source_file.clone())
            .or_else(|| tables.first().map(|t| t.source_file.clone()))
            .unwrap_or_else(|| main_tex_rel.to_owned()),
        line: results_sec
            .map(|s| s.line)
            .or_else(|| tables.first().and_then(|t| t.line)),
        page_hint: results_sec
            .and_then(|s| s.page_hint)
            .or_else(|| tables.first().and_then(|t| t.page_hint)),
        asset_urls: Vec::new(),
        status: if results_sec.is_none() && tables.is_empty() {
            "empty".to_owned()
        } else {
            "ready".to_owned()
        },
    };

    // Step 4: What Changed Recently
    let mut diff_bullets = Vec::new();
    for cf in recent_changes.changed_files.iter().take(4) {
        let hint = if cf.section_hints.is_empty() {
            String::new()
        } else {
            format!(" ({})", cf.section_hints.join(", "))
        };
        diff_bullets.push(format!("[{}] {}{hint}", cf.status, cf.path));
    }
    for commit in recent_changes.recent_commits.iter().take(3) {
        diff_bullets.push(format!("{} · {}", commit.sha, commit.summary));
    }
    let primary_changed_file = recent_changes
        .changed_files
        .first()
        .map(|f| f.path.clone())
        .or_else(|| {
            recent_changes
                .recent_commits
                .first()
                .and_then(|c| c.files.first().cloned())
        })
        .unwrap_or_else(|| main_tex_rel.to_owned());
    let changed_sec = sections
        .iter()
        .find(|s| s.source_file == primary_changed_file);
    let step4 = ReadingGuideStep {
        step: 4,
        id: "recent_iteration".to_owned(),
        title: "What Changed Recently".to_owned(),
        summary: recent_changes.summary.clone(),
        bullets: diff_bullets,
        section_anchor: changed_sec.map(|s| s.anchor.clone()).unwrap_or_default(),
        section_title: changed_sec.map(|s| s.title.clone()).unwrap_or_default(),
        source_file: primary_changed_file,
        line: changed_sec.map(|s| s.line).or(Some(1)),
        page_hint: changed_sec.and_then(|s| s.page_hint),
        asset_urls: Vec::new(),
        status: if recent_changes.changed_files.is_empty()
            && recent_changes.recent_commits.is_empty()
        {
            "empty".to_owned()
        } else {
            "ready".to_owned()
        },
    };

    let step5 = build_reading_guide_step5(main_tex_rel, check_health);

    vec![step1, step2, step3, step4, step5]
}

fn build_reading_guide_step5(
    main_tex_rel: &str,
    check_health: &PaperCheckHealth,
) -> ReadingGuideStep {
    // Step 5: Open Review & Paper Check Items
    let issue_bullets: Vec<String> = check_health
        .issues
        .iter()
        .take(5)
        .map(|iss| {
            if iss.source_file.is_empty() {
                iss.message.clone()
            } else if let Some(ln) = iss.line {
                format!("{}:{ln} — {}", iss.source_file, iss.message)
            } else {
                format!("{} — {}", iss.source_file, iss.message)
            }
        })
        .collect();
    let top_issue = check_health.issues.first();
    let step5_summary = if let Some(score) = &check_health.review_score {
        let venue = check_health.review_venue.as_deref().unwrap_or("Review");
        format!(
            "{venue} {score} · {} blockers, {} warnings",
            check_health.open_blocker_count, check_health.warning_count
        )
    } else if check_health.open_blocker_count > 0 || check_health.warning_count > 0 {
        format!(
            "{} blockers, {} warnings",
            check_health.open_blocker_count, check_health.warning_count
        )
    } else {
        check_health.review_summary.clone().unwrap_or_default()
    };
    ReadingGuideStep {
        step: 5,
        id: "open_review_items".to_owned(),
        title: "Open Review & Check Items".to_owned(),
        summary: step5_summary,
        bullets: issue_bullets,
        section_anchor: String::new(),
        section_title: String::new(),
        source_file: top_issue
            .map(|i| i.source_file.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| main_tex_rel.to_owned()),
        line: top_issue.and_then(|i| i.line),
        page_hint: top_issue.and_then(|i| i.page_hint),
        asset_urls: Vec::new(),
        status: if check_health.open_blocker_count > 0 || check_health.warning_count > 0 {
            "attention".to_owned()
        } else if !check_health.passed_checks {
            "empty".to_owned()
        } else {
            "clean".to_owned()
        },
    }
}

/// Patch a storage-backed [`CachedReviewHint`] directly into an overview produced
/// with `cached_review: None`, matching a full second [`analyze_paper_project`] pass
/// without re-reading the filesystem or re-running TeX/SyncTeX/Git analysis.
pub fn apply_cached_review_hint(overview: &mut PaperProjectOverview, hint: &CachedReviewHint) {
    if let Some(primary) = overview.manuscripts.first_mut() {
        apply_manuscript_review(primary, hint);
    }
}

/// Attach only a review of this manuscript. A local report keeps its own metadata.
pub fn apply_manuscript_review(ms: &mut PaperManuscriptOverview, hint: &CachedReviewHint) {
    if ms.pdf_is_stale {
        return;
    }
    let (mut cached_score, cached_venue, cached_summary, cached_issues) =
        extract_cached_review_fields(hint);
    let venue = cached_venue
        .as_deref()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let axes = if matches!(venue.as_str(), "ACL" | "EMNLP") {
        let axes = crate::review::arr_assessment(&hint.review_body);
        cached_score = axes["oa"]["score"].as_f64().map(|n| n.to_string());
        axes
    } else {
        serde_json::json!({})
    };
    let values = extract_review_values(&hint.review_body, "");
    let inferred_decision = values["decision"]
        .as_str()
        .and_then(|s| normalize_review_decision(Some(s)))
        .or_else(|| {
            cached_score
                .as_deref()
                .and_then(|s| s.parse::<f64>().ok())
                .map(|score| {
                    let v = if venue.is_empty() {
                        "generic"
                    } else {
                        venue.as_str()
                    };
                    let dec =
                        tofu_research::research::iteration::decision_from_venue_score(v, score);
                    normalize_review_decision(Some(dec)).unwrap_or("borderline_reject")
                })
        });
    ms.check_health.simulated_review = Some(SimulatedReview {
        venue,
        axes,
        revision_plan: values["revision_plan"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    });
    if ms.check_health.review_score.is_some() || ms.check_health.has_local_review_venue {
        if ms.check_health.review_decision.is_none() {
            ms.check_health.review_decision = inferred_decision.map(str::to_owned);
            recompute_submission_readiness(ms);
        }
        return;
    }
    if ms.check_health.review_score.is_none() {
        ms.check_health.review_score = cached_score.clone();
    }
    if ms.check_health.review_decision.is_none() {
        ms.check_health.review_decision = inferred_decision.map(str::to_owned);
    }
    if !ms.check_health.has_local_review_venue {
        if let Some(venue) = cached_venue.clone() {
            ms.check_health.review_venue = Some(venue);
        }
    }
    if ms.check_health.review_summary.is_none() {
        ms.check_health.review_summary = cached_summary.clone();
    }
    if !ms.check_health.has_local_review_issues && !cached_issues.is_empty() {
        let accepted = matches!(inferred_decision, Some("accept" | "strong_accept"));
        for mut iss in cached_issues.iter().cloned() {
            if accepted && iss.severity == "warning" {
                iss.severity = "info".to_owned();
            }
            ms.check_health.issues.push(iss);
        }
        ms.check_health.has_local_review_issues = true;
        if ms.main_tex_path.is_some() {
            ms.check_health
                .issues
                .sort_by_key(|iss| match iss.severity.as_str() {
                    "error" => 0u8,
                    "warning" => 1u8,
                    _ => 2u8,
                });
        }
    }
    ms.check_health.open_blocker_count = ms
        .check_health
        .issues
        .iter()
        .filter(|i| i.severity == "error")
        .count();
    ms.check_health.warning_count = ms
        .check_health
        .issues
        .iter()
        .filter(|i| i.severity == "warning")
        .count();
    if ms.main_tex_path.is_some() {
        ms.check_health.passed_checks =
            ms.check_health.open_blocker_count == 0 && ms.compile_status != "error";
    }
    if let Some(step5) = ms
        .reading_guide
        .iter_mut()
        .find(|step| step.id == "open_review_items")
    {
        let rel = ms
            .main_tex_path
            .as_deref()
            .or(ms.pdf_rel_path.as_deref())
            .unwrap_or("");
        *step5 = build_reading_guide_step5(rel, &ms.check_health);
    }
    recompute_submission_readiness(ms);
}

fn value_string_list(val: &Value, key: &str) -> Vec<String> {
    val.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn truncate_text(raw: &str, max_chars: usize) -> String {
    let clean = raw.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_owned();
    }
    let mut out: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn parse_year_token(text: &str) -> Option<u32> {
    crate::submission_bundle::extract_year_from_str(text)
}

/// Load the optional `.tofu_paper_meta.json` written by `paper_frame`
/// (manuscript directory first, then project root) while recording both paths
/// in the watch manifest so metadata edits invalidate cached overviews.
fn load_paper_meta_for(
    root: &Path,
    main_dir: &Path,
    main_rel: &str,
    recorder: &mut WatchRecorder,
) -> Value {
    for meta_dir in [main_dir, root] {
        let path = meta_dir.join(".tofu_paper_meta.json");
        recorder.record_file(&path);
        let Some(bytes) = safe_read_file_inside(root, &path) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            continue;
        };
        if !val.as_object().is_some_and(|obj| !obj.is_empty()) {
            continue;
        }
        if crate::tex_diagnostics::declared_entry_tex(&val).is_some() {
            let matches = crate::tex_diagnostics::resolve_declared_entry_tex(root, meta_dir, &val)
                .is_some_and(|(_, rel)| rel == main_rel);
            if !matches {
                continue;
            }
        }
        return val;
    }
    Value::Null
}

/// Load the per-project user submission override document (`.tofu/paper_submission_overrides.json`).
fn load_submission_overrides(
    root: &Path,
    recorder: &mut WatchRecorder,
) -> HashMap<String, SubmissionOverride> {
    let path = root.join(SUBMISSION_OVERRIDE_REL_PATH);
    recorder.record_file(&path);
    if let Some(parent) = path.parent() {
        recorder.record_dir(parent);
    }
    let Some(bytes) = safe_read_file_inside(root, &path) else {
        return HashMap::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    if let Some(manuscripts) = val.get("manuscripts").and_then(Value::as_object) {
        for (id, row) in manuscripts {
            let force_submit = row
                .get("force_submit")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let reason = row
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if !force_submit && reason.is_empty() {
                continue;
            }
            out.insert(
                id.clone(),
                SubmissionOverride {
                    force_submit,
                    reason,
                    updated_at_ms: row.get("updated_at_ms").and_then(Value::as_i64),
                },
            );
        }
    }
    out
}

/// Run the pinned venue-policy gate (`audit_venue_conformance`) and CCF-A
/// manuscript completeness gate (`audit_manuscript_completeness`) when both a
/// venue target and TeX sources exist.
fn compute_venue_gate(
    meta: &Value,
    venue_hint: Option<&str>,
    main_raw: &str,
    sources: &[(String, String)],
    log_text: Option<&str>,
    aux_text: Option<&str>,
    pdf_text: Option<&str>,
) -> (
    Option<String>,
    Option<u32>,
    Option<VenueGateSummary>,
    Option<tofu_research::research::paper_depth::ManuscriptCompletenessAudit>,
) {
    let meta_venue = meta
        .get("venue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let venue = meta_venue
        .map(str::to_owned)
        .or_else(|| venue_hint.map(str::to_owned));
    let year = meta
        .get("year")
        .and_then(|v| {
            v.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .or_else(|| v.as_str().and_then(parse_year_token))
        })
        .or_else(|| venue.as_deref().and_then(parse_year_token));
    let Some(venue_label) = venue.as_deref() else {
        return (None, year, None, None);
    };
    if main_raw.trim().is_empty() {
        return (venue, year, None, None);
    }
    let stage = meta
        .get("stage")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("submission");
    let paper_type = meta
        .get("paper_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("long");
    let compile_qa = log_text
        .map(|log| tofu_research::research::document::parse_compile_logs(log, aux_text, None));
    let catalogue = tofu_research::research::venue::shipped_catalogue();
    let audit = tofu_research::research::venue::audit_venue_conformance(
        venue_label,
        stage,
        Some(paper_type),
        main_raw,
        sources,
        compile_qa.as_ref(),
        pdf_text,
        &catalogue,
    );
    let errors = value_string_list(&audit, "errors");
    let warnings = value_string_list(&audit, "warnings");
    let passed = audit
        .get("passed")
        .and_then(Value::as_bool)
        .unwrap_or(errors.is_empty());
    let page_limit_u64 = audit.get("page_limit").and_then(Value::as_u64).unwrap_or(8);
    let page_limit = u32::try_from(page_limit_u64).ok();
    let completeness = tofu_research::research::paper_depth::audit_manuscript_completeness(
        venue_label,
        paper_type,
        page_limit_u64,
        main_raw,
        sources,
        compile_qa.as_ref(),
        pdf_text,
    );
    let completeness_opt = completeness.active.then_some(completeness);
    let gate = VenueGateSummary {
        venue: Some(venue_label.to_owned()),
        stage: Some(stage.to_owned()),
        paper_type: Some(paper_type.to_owned()),
        passed: Some(passed),
        page_limit,
        errors,
        warnings,
    };
    (venue, year, Some(gate), completeness_opt)
}

fn normalize_review_decision(raw: Option<&str>) -> Option<&'static str> {
    match tofu_research::research::iteration::normalize_ccfa_decision(raw) {
        Some("strong_accept" | "accept") => Some("accept"),
        Some("weak_accept" | "borderline_accept") => Some("borderline_accept"),
        Some("weak_reject" | "borderline_reject") => Some("borderline_reject"),
        Some("reject" | "strong_reject") => Some("reject"),
        _ => None,
    }
}

/// Path identity of a manuscript without its `.tex`/`.pdf` extension, lowercased
/// with forward slashes (`paper/main.tex` and `paper/main.pdf` → `paper/main`).
fn manuscript_identity(rel: &str) -> Option<String> {
    let normalized = rel.trim().replace('\\', "/");
    let normalized = normalized.trim_start_matches("./");
    if normalized.is_empty() {
        return None;
    }
    let path = Path::new(normalized);
    let stem = path.file_stem().and_then(|s| s.to_str())?.trim();
    if stem.is_empty() {
        return None;
    }
    let parent = path
        .parent()
        .and_then(|p| p.to_str())
        .map(str::trim)
        .filter(|p| !p.is_empty() && *p != ".")
        .unwrap_or("");
    let joined = if parent.is_empty() {
        stem.to_owned()
    } else {
        format!("{parent}/{stem}")
    };
    Some(joined.to_ascii_lowercase())
}

/// A panel receipt may only govern the manuscript it names. The receipt keeps
/// the workspace-relative or manuscript-dir-relative path the panel reviewed;
/// empty/missing identity is unknown and never verifies. The receipt identity
/// must equal the current manuscript identity or be a component-boundary
/// suffix of it (`main` matches `paper/main`), never a different sibling paper.
fn panel_receipt_manuscript_matches(
    receipt_rel: &str,
    main_rel: Option<&str>,
    pdf_rel: Option<&str>,
) -> bool {
    let Some(receipt_id) = manuscript_identity(receipt_rel) else {
        return false;
    };
    [main_rel, pdf_rel]
        .into_iter()
        .flatten()
        .filter_map(manuscript_identity)
        .any(|current| {
            current == receipt_id
                || current.ends_with(&format!("/{receipt_id}"))
                || receipt_id.ends_with(&format!("/{current}"))
        })
}

/// A panel receipt is bound to the venue edition it reviewed: switching the
/// target venue (or its year) makes the old receipt stale, never a pass. The
/// receipt path fills a missing year from explicit edition dirs (`acl2027/`).
fn panel_receipt_venue_matches(
    receipt_venue: &str,
    receipt_manuscript_rel: &str,
    target_venue: Option<&str>,
    target_year: Option<u32>,
) -> bool {
    let Some(target) = target_venue.map(str::trim).filter(|v| !v.is_empty()) else {
        return false;
    };
    let Some(receipt_norm) = crate::submission_bundle::normalize_venue(
        Some(receipt_venue),
        Some(receipt_manuscript_rel),
    ) else {
        return false;
    };
    let Some(target_norm) = crate::submission_bundle::normalize_venue(Some(target), None) else {
        return false;
    };
    let target_year = target_year.or(target_norm.year);
    receipt_norm.family == target_norm.family
        && match (receipt_norm.year, target_year) {
            (Some(receipt_year), Some(target_year)) => receipt_year == target_year,
            (None, Some(_)) => false,
            _ => true,
        }
}

/// Fail closed on internally incoherent receipts: an accepted verdict must
/// match the panel's own bar (positive normalized consensus, unbiased
/// multi-model independence, empty gaps, zero fatal flaws and zero rejecting
/// reviewers), and an unrecognized consensus decision is unknown, never a pass.
fn panel_receipt_is_coherent(
    receipt: &tofu_research::research::iteration::MultiModelPanelReceipt,
) -> bool {
    let Some(decision) = tofu_research::research::iteration::normalize_ccfa_decision(Some(
        &receipt.consensus_decision,
    )) else {
        return false;
    };
    if !receipt.accepted_ccfa {
        return true;
    }
    matches!(decision, "strong_accept" | "accept" | "weak_accept")
        && receipt.blocking_gaps.is_empty()
        && receipt.fatal_flaws.is_empty()
        && receipt.reject_reviewer_count == 0
        && receipt.unbiased_multi_model
        && receipt.independent_model_count >= 2
        && receipt.distinct_creator_families.len() >= 2
}

/// Load a content-addressed multi-model CCF-A panel receipt (`.tofu/paper_panel_review.json`)
/// only when it is current for this manuscript version: `pdf_sha256` matches
/// the live compiled PDF bytes, the source has not moved past that PDF, and the
/// receipt names this manuscript and its current target venue.
fn load_verified_panel_review(
    root: &Path,
    main_dir: &Path,
    workspace_pdf: Option<&Path>,
    pdf_is_stale: bool,
    target_venue: Option<&str>,
    target_year: Option<u32>,
    main_rel: Option<&str>,
    recorder: &mut WatchRecorder,
) -> Option<tofu_research::research::iteration::MultiModelPanelReceipt> {
    let mut candidate_paths = vec![main_dir.join(".tofu/paper_panel_review.json")];
    let root_panel = root.join(".tofu/paper_panel_review.json");
    if !candidate_paths.contains(&root_panel) {
        candidate_paths.push(root_panel);
    }
    for p in &candidate_paths {
        recorder.record_file(p);
    }
    if pdf_is_stale {
        return None;
    }
    let pdf_path = workspace_pdf?;
    let live_pdf_sha = crate::figure_audit_receipt::sha256_file_hex(pdf_path)?;
    let pdf_rel = path_to_posix(root, pdf_path);
    for p in candidate_paths {
        let Some(bytes) = safe_read_file_inside(root, &p) else {
            continue;
        };
        let Ok(receipt) = serde_json::from_slice::<
            tofu_research::research::iteration::MultiModelPanelReceipt,
        >(&bytes) else {
            continue;
        };
        if receipt.schema != tofu_research::research::iteration::PANEL_REVIEW_SCHEMA
            || receipt.pdf_sha256.is_empty()
            || !receipt.pdf_sha256.eq_ignore_ascii_case(&live_pdf_sha)
        {
            continue;
        }
        if !panel_receipt_manuscript_matches(
            &receipt.manuscript_rel_path,
            main_rel,
            pdf_rel.as_deref(),
        ) {
            continue;
        }
        if !panel_receipt_venue_matches(
            &receipt.venue,
            &receipt.manuscript_rel_path,
            target_venue,
            target_year,
        ) {
            continue;
        }
        if !panel_receipt_is_coherent(&receipt) {
            continue;
        }
        return Some(receipt);
    }
    None
}

/// Project a verified panel receipt onto the deterministic review fields so
/// full-overview and summary acceptance share one identical input state.
fn apply_panel_review_to_check_health(
    check_health: &mut PaperCheckHealth,
    panel: &tofu_research::research::iteration::MultiModelPanelReceipt,
) {
    check_health.review_decision = Some(panel.consensus_decision.clone());
    check_health.review_score = Some(format!(
        "{:.1}/{:.0}",
        panel.ac_venue_overall, panel.acceptance_bar.scale_max
    ));
    check_health.review_venue = Some(panel.venue.clone());
    check_health.review_summary = Some(panel.rationale.clone());
}

fn simulated_review_from_health(check_health: &PaperCheckHealth) -> Option<SimulatedReviewSummary> {
    let existing = check_health.simulated_review.as_ref();
    let has_review = existing.is_some()
        || check_health.review_score.is_some()
        || check_health.review_summary.is_some()
        || check_health.review_decision.is_some()
        || check_health
            .issues
            .iter()
            .any(|iss| iss.source == "paper_review");
    if !has_review {
        return None;
    }
    let venue = existing
        .map(|review| review.venue.trim())
        .filter(|venue| !venue.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            check_health
                .review_venue
                .clone()
                .filter(|venue| !venue.trim().is_empty())
        });
    let weaknesses: Vec<String> = check_health
        .issues
        .iter()
        .filter(|iss| iss.source == "paper_review")
        .map(|iss| truncate_text(&iss.message, 240))
        .filter(|msg| !msg.is_empty())
        .take(8)
        .collect();
    Some(SimulatedReviewSummary {
        simulated: true,
        source: if existing.is_some() {
            "cached_paper_review".to_owned()
        } else {
            "paper_review_receipt".to_owned()
        },
        venue,
        overall_score: check_health.review_score.clone(),
        decision: check_health.review_decision.clone(),
        summary: check_health.review_summary.clone(),
        axes: existing
            .map(|review| review.axes.clone())
            .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        revision_plan: existing
            .map(|review| review.revision_plan.clone())
            .unwrap_or_default(),
        weaknesses,
    })
}

fn parse_fraction_spec(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if !(trimmed.contains("\\linewidth")
        || trimmed.contains("\\textwidth")
        || trimmed.contains("\\columnwidth")
        || trimmed.contains("\\hsize"))
    {
        return None;
    }
    let num: String = trimmed
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v > 0.0)
}

fn parse_cm_spec(raw: &str) -> Option<f64> {
    let trimmed = raw.trim();
    if !trimmed.contains("cm") {
        return None;
    }
    let num: String = trimmed
        .chars()
        .skip_while(|c| !(c.is_ascii_digit() || *c == '.'))
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    num.parse::<f64>()
        .ok()
        .filter(|v| v.is_finite() && *v >= 0.0)
}

fn figure_body_is_vector(body: &str) -> bool {
    body.contains("\\begin{tikzpicture}")
        || body.contains("\\begin{axis}")
        || body.contains("\\begin{groupplot}")
}

fn extract_tikz_node_texts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = body[pos..].find("\\node") {
        let after_cmd = pos + rel + "\\node".len();
        let Some(open_rel) = body[after_cmd..].find('{') else {
            break;
        };
        let open = after_cmd + open_rel;
        let (raw, next) = balanced_braces(body, open);
        let cleaned = clean_latex_prose(&raw).trim().to_string();
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
        pos = next.max(after_cmd + 1);
    }
    out
}

fn extract_axis_label_texts(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for key in ["xlabel", "ylabel"] {
        let mut pos = 0usize;
        while let Some(rel) = body[pos..].find(key) {
            let mut cursor = pos + rel + key.len();
            while cursor < body.len()
                && body[cursor..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_whitespace() || c == '=')
            {
                cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
            }
            if body[cursor..].starts_with('{') {
                let (raw, next) = balanced_braces(body, cursor);
                let cleaned = clean_latex_prose(&raw).trim().to_string();
                if !cleaned.is_empty() {
                    out.push(cleaned);
                }
                pos = next.max(cursor + 1);
            } else {
                pos = cursor.max(pos + 1);
            }
        }
    }
    out
}

struct MiniPanelSpec {
    alignment: Option<PanelAlignment>,
    width_fraction: Option<f64>,
}

fn extract_minipages(body: &str) -> Vec<MiniPanelSpec> {
    let mut panels = Vec::new();
    let mut pos = 0usize;
    let needle = "\\begin{minipage}";
    while let Some(rel) = body[pos..].find(needle) {
        let mut cursor = pos + rel + needle.len();
        while cursor < body.len()
            && body[cursor..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
        }
        let mut alignment = None;
        if body[cursor..].starts_with('[') {
            if let Some(close) = body[cursor..].find(']') {
                alignment = match body[cursor + 1..cursor + close].trim() {
                    "t" => Some(PanelAlignment::Top),
                    "b" => Some(PanelAlignment::Bottom),
                    "c" => Some(PanelAlignment::Center),
                    _ => None,
                };
                cursor += close + 1;
            }
        }
        while cursor < body.len()
            && body[cursor..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace)
        {
            cursor += body[cursor..].chars().next().map_or(0, char::len_utf8);
        }
        let mut width_fraction = None;
        if body[cursor..].starts_with('{') {
            width_fraction = parse_fraction_spec(&balanced_braces(body, cursor).0);
        }
        panels.push(MiniPanelSpec {
            alignment,
            width_fraction,
        });
        pos = cursor.max(pos + needle.len());
    }
    panels
}

fn extract_panel_gutter_cm(body: &str) -> Option<f64> {
    let mut best: Option<f64> = None;
    for (needle, braced) in [("\\hspace{", true), ("horizontal sep=", false)] {
        let mut pos = 0usize;
        while let Some(rel) = body[pos..].find(needle) {
            let start = pos + rel + needle.len();
            let raw = if braced && body[start..].starts_with('{') {
                balanced_braces(body, start).0
            } else {
                body[start..]
                    .split([',', ']', '\n'])
                    .next()
                    .unwrap_or("")
                    .to_string()
            };
            if let Some(v) = parse_cm_spec(&raw) {
                best = Some(best.map_or(v, |b: f64| b.min(v)));
            }
            pos = start.max(pos + 1);
        }
    }
    best
}

fn extract_min_font_pt(body: &str) -> f64 {
    let mut min_pt = 10.0f64;
    for (cmd, pt) in [
        ("\\tiny", 5.0),
        ("\\scriptsize", 7.0),
        ("\\footnotesize", 8.0),
        ("\\small", 9.0),
        ("\\normalsize", 10.0),
    ] {
        if body.contains(cmd) && pt < min_pt {
            min_pt = pt;
        }
    }
    min_pt
}

fn detect_body_palette(body: &str) -> PalettePreset {
    let lower = body.to_ascii_lowercase();
    if lower.contains("0072b2") || lower.contains("okabe") {
        PalettePreset::OkabeIto
    } else if lower.contains("3c5488") || lower.contains("nature") || lower.contains("npg") {
        PalettePreset::Nature
    } else if lower.contains("003b73") || lower.contains("acl_classic") {
        PalettePreset::Acl
    } else {
        PalettePreset::Editorial
    }
}

fn overview_figure_audit_input(body: &str) -> FigureAuditInput {
    let mut input = FigureAuditInput {
        role: FigureRole::Other,
        box_count: None,
        concrete_examples: None,
        has_quantitative_values: None,
        labels: Vec::new(),
        label_budget_chars: None,
        is_decorative_only: false,
        prose_chars: None,
        caption_dependent: None,
        panel_width_fraction: None,
        panel_gutter_cm: None,
        panel_vertical_alignment: None,
        font_size_pt: None,
        palette: None,
        text_overlaps: None,
        graphic_overlaps: None,
        edge_clipped: None,
        t2i_assisted: None,
    };
    if !figure_body_is_vector(body) {
        return input;
    }
    let node_texts = extract_tikz_node_texts(body);
    let mut labels = node_texts.clone();
    for text in extract_axis_label_texts(body) {
        if !labels.contains(&text) {
            labels.push(text);
        }
    }
    let prose_chars: usize = node_texts.iter().map(|t| t.chars().count()).sum();
    let panels = extract_minipages(body);
    let (width_fraction, gutter_cm, alignment) = if panels.len() >= 2 {
        let min_width = panels
            .iter()
            .map(|p| p.width_fraction)
            .collect::<Option<Vec<f64>>>()
            .map(|widths| widths.into_iter().fold(f64::INFINITY, f64::min));
        let alignment = if panels
            .iter()
            .any(|p| p.alignment == Some(PanelAlignment::Top))
        {
            Some(PanelAlignment::Top)
        } else if panels
            .iter()
            .any(|p| p.alignment == Some(PanelAlignment::Bottom))
        {
            Some(PanelAlignment::Bottom)
        } else {
            Some(PanelAlignment::Center)
        };
        (min_width, extract_panel_gutter_cm(body), alignment)
    } else {
        (Some(1.0), Some(0.25), Some(PanelAlignment::Center))
    };
    input.role = if body.contains("\\begin{axis}") || body.contains("\\begin{groupplot}") {
        FigureRole::ResultChart
    } else if body.contains("hero_example") {
        FigureRole::ConceptHero
    } else {
        FigureRole::Other
    };
    input.has_quantitative_values = match input.role {
        FigureRole::ResultChart => {
            if body.contains("\\addplot") || body.contains("xbar") || body.contains("ybar") {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    };
    input.labels = labels;
    input.prose_chars = Some(prose_chars);
    input.caption_dependent = Some(input.labels.is_empty());
    input.panel_width_fraction = width_fraction;
    input.panel_gutter_cm = gutter_cm;
    input.panel_vertical_alignment = alignment;
    input.font_size_pt = Some(extract_min_font_pt(body));
    input.palette = Some(detect_body_palette(body));
    input
}

fn extract_overview_includegraphics_paths(tex_body: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(re) = re_includegraphics() {
        for cap in re.captures_iter(tex_body) {
            if let Some(m) = cap.get(1) {
                let target = m.as_str().trim();
                if !target.is_empty() && !out.iter().any(|p| p == target) {
                    out.push(target.to_string());
                }
            }
        }
    }
    out
}

struct FigureMeasurementBinding {
    labels: Vec<String>,
    abs_path: Option<PathBuf>,
    rel_from_root: Option<String>,
    is_vector: bool,
}

fn strip_figure_labels(body: &str) -> Vec<String> {
    let mut labels = Vec::new();
    if let Some(re) = re_label_cmd() {
        for cap in re.captures_iter(body) {
            if let Some(m) = cap.get(1) {
                let label = m.as_str().trim();
                if !label.is_empty() && !labels.iter().any(|l| l == label) {
                    labels.push(label.to_string());
                }
            }
        }
    }
    labels
}

fn build_figure_measurement_bindings(
    root: &Path,
    main_dir: &Path,
    graphicspaths: &[String],
    stripped: &[(String, String)],
) -> Vec<FigureMeasurementBinding> {
    let mut out = Vec::new();
    for (rel, raw) in stripped {
        for (env_name, _, body) in iter_latex_environments(raw, FLOAT_ENVS) {
            if !env_name.starts_with("figure") {
                continue;
            }
            let labels = strip_figure_labels(body);
            if labels.is_empty() {
                continue;
            }
            let src_dir = Path::new(rel)
                .parent()
                .map(|p| root.join(p))
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| main_dir.to_path_buf());
            let targets = extract_overview_includegraphics_paths(body);
            let mut abs_path = None;
            let mut rel_from_root = None;
            // Multi-graphic floats bind the primary (first) \includegraphics.
            if let Some(primary) = targets.first() {
                if let Some((resolved_rel, _)) =
                    resolve_graphic_asset(root, &src_dir, graphicspaths, primary)
                        .or_else(|| resolve_graphic_asset(root, main_dir, graphicspaths, primary))
                {
                    let abs = root.join(&resolved_rel);
                    if path_to_posix(root, &abs).as_deref() == Some(resolved_rel.as_str()) {
                        rel_from_root = Some(resolved_rel);
                        abs_path = Some(abs);
                    }
                }
            }
            out.push(FigureMeasurementBinding {
                labels,
                abs_path,
                rel_from_root,
                is_vector: figure_body_is_vector(body),
            });
        }
    }
    out
}

fn validate_figure_measurement_bindings(
    file: &crate::figure_measurements::FigureMeasurementsFile,
    bindings: &[FigureMeasurementBinding],
) -> bool {
    let mut used = Vec::new();
    for row in &file.figures {
        let mut matching = bindings
            .iter()
            .enumerate()
            .filter(|(_, binding)| binding.labels.iter().any(|l| l == &row.figure_label));
        let Some((idx, binding)) = matching.next() else {
            return false;
        };
        if matching.next().is_some() || used.contains(&idx) {
            return false;
        }
        used.push(idx);
        if binding.is_vector {
            return false;
        }
        let (Some(abs_path), Some(rel_from_root)) =
            (binding.abs_path.as_ref(), binding.rel_from_root.as_ref())
        else {
            return false;
        };
        if !crate::figure_measurements::row_bound_to_disk_pdf(row, rel_from_root, abs_path) {
            return false;
        }
    }
    true
}

fn audit_overview_figures(
    sources: &[(String, String, Option<i64>)],
    figures: &[PaperVisualAsset],
) -> FigureAuditSummary {
    audit_overview_figures_with_receipts(None, None, None, &[], sources, figures, None)
}

fn audit_overview_figures_with_receipts(
    root: Option<&Path>,
    main_dir: Option<&Path>,
    main_rel: Option<&str>,
    graphicspaths: &[String],
    sources: &[(String, String, Option<i64>)],
    figures: &[PaperVisualAsset],
    mut recorder: Option<&mut WatchRecorder>,
) -> FigureAuditSummary {
    let mut receipt_stores: Vec<(
        PathBuf,
        crate::figure_audit_receipt::FigureAuditReceiptStore,
    )> = Vec::new();
    if let Some(mdir) = main_dir {
        if let Some(ref mut rec) = recorder {
            rec.record_file(&mdir.join(crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_REL_PATH));
        }
        let store = crate::figure_audit_receipt::load_receipt_store(mdir);
        if !store.entries.is_empty() {
            receipt_stores.push((mdir.to_path_buf(), store));
        }
    }
    if let Some(r) = root {
        if let Some(ref mut rec) = recorder {
            rec.record_file(&r.join(crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_REL_PATH));
        }
        if main_dir != Some(r) {
            let store = crate::figure_audit_receipt::load_receipt_store(r);
            if !store.entries.is_empty() {
                receipt_stores.push((r.to_path_buf(), store));
            }
        }
    }

    let mut measurement_candidate: Option<crate::figure_measurements::FigureMeasurementsFile> =
        None;
    if let (Some(_), Some(mdir)) = (root, main_dir) {
        if let Some(rec) = recorder {
            rec.record_file(&mdir.join(crate::figure_measurements::FIGURE_MEASUREMENTS_REL_PATH));
        }
        if let Some(expected_main) = main_rel {
            if let Some(file) = crate::figure_measurements::load_figure_measurements(mdir) {
                if crate::figure_measurements::manuscript_path_matches(&file, expected_main) {
                    measurement_candidate = Some(file);
                }
            }
        }
    }

    let lookup_verified_receipt = |rel: &str,
                                   body: &str,
                                   float_labels: &[String]|
     -> Option<FigureAuditInput> {
        if receipt_stores.is_empty() || float_labels.is_empty() {
            return None;
        }
        let expected_labels: Vec<&str> = float_labels.iter().map(String::as_str).collect();
        let r = root?;
        let mdir = main_dir.unwrap_or(r);
        let src_dir = Path::new(rel)
            .parent()
            .map(|p| r.join(p))
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| mdir.to_path_buf());
        let targets = extract_overview_includegraphics_paths(body);
        if targets.is_empty() {
            return None;
        }
        let mut verified_entries = Vec::new();
        for target in &targets {
            let resolved = resolve_graphic_asset(r, &src_dir, graphicspaths, target)
                .or_else(|| resolve_graphic_asset(r, mdir, graphicspaths, target));
            let Some((rel_from_root, _)) = resolved else {
                continue;
            };
            let abs_path = r.join(&rel_from_root);
            let rel_from_main = path_to_posix(mdir, &abs_path);
            let mut candidates: Vec<&str> = vec![rel_from_root.as_str(), target.as_str()];
            if let Some(rm) = rel_from_main.as_deref() {
                candidates.push(rm);
            }
            let mut matched = None;
            for (_store_root, store) in &receipt_stores {
                if let Some(entry) = crate::figure_audit_receipt::verified_receipt_for_disk_file(
                    store,
                    &abs_path,
                    &candidates,
                    &expected_labels,
                ) {
                    matched = Some(entry);
                    break;
                }
            }
            if let Some(entry) = matched {
                verified_entries.push(entry);
            }
        }
        if verified_entries.len() != targets.len() {
            return None;
        }
        // Exact float label binding: every entry must name one of this float's
        // actual TeX labels and all entries for a multi-graphic float must agree.
        let first_label = verified_entries[0].figure_label.as_deref()?;
        if !float_labels.iter().any(|l| l == first_label)
            || verified_entries
                .iter()
                .any(|e| e.figure_label.as_deref() != Some(first_label))
        {
            return None;
        }
        let first = &verified_entries[0];
        let first_role = first.role;
        let first_palette = first.palette;
        // Role/palette must agree across all graphics of one float; disagreement
        // is unverifiable evidence (fail-closed, never silently take the first).
        if verified_entries
            .iter()
            .any(|e| e.role != first_role || e.palette != first_palette)
        {
            return None;
        }
        let mut combined = first.to_audit_input();
        // Aggregate every graphic's measured defects: OR booleans, sum overlap
        // counts, so a defect on any non-first graphic still blocks.
        combined.text_overlaps = Some(
            verified_entries
                .iter()
                .map(|e| e.text_overlaps)
                .fold(0usize, usize::saturating_add),
        );
        combined.graphic_overlaps = Some(
            verified_entries
                .iter()
                .map(|e| e.graphic_overlaps)
                .fold(0usize, usize::saturating_add),
        );
        combined.edge_clipped = Some(verified_entries.iter().any(|e| e.edge_clipped));
        combined.t2i_assisted = Some(verified_entries.iter().any(|e| e.t2i_assisted));
        combined.is_decorative_only = verified_entries.iter().any(|e| e.is_decorative_only);
        if verified_entries.len() > 1 {
            combined.prose_chars = Some(
                verified_entries
                    .iter()
                    .map(|e| e.prose_chars)
                    .fold(0usize, usize::saturating_add),
            );
            combined.caption_dependent = Some(verified_entries.iter().all(|e| e.caption_dependent));
            combined.panel_width_fraction = Some(
                verified_entries
                    .iter()
                    .map(|e| e.panel_width_fraction)
                    .fold(f64::INFINITY, f64::min),
            );
            combined.panel_gutter_cm = Some(
                verified_entries
                    .iter()
                    .map(|e| e.panel_gutter_cm)
                    .fold(f64::INFINITY, f64::min),
            );
            combined.font_size_pt = Some(
                verified_entries
                    .iter()
                    .map(|e| e.font_size_pt)
                    .fold(f64::INFINITY, f64::min),
            );
            for e in verified_entries.iter().skip(1) {
                for lbl in &e.labels {
                    if !combined.labels.contains(lbl) {
                        combined.labels.push(lbl.clone());
                    }
                }
            }
        }
        Some(combined)
    };

    let stripped: Vec<(String, String)> = sources
        .iter()
        .map(|(rel, raw, _)| (rel.clone(), strip_tex_comments(raw)))
        .collect();
    let measurement_file = match (measurement_candidate, root, main_dir) {
        (Some(file), Some(root_path), Some(mdir)) => {
            let bindings =
                build_figure_measurement_bindings(root_path, mdir, graphicspaths, &stripped);
            if validate_figure_measurement_bindings(&file, &bindings) {
                Some(file)
            } else {
                None
            }
        }
        _ => None,
    };
    let lookup_verified_measurement = |body: &str| -> Option<FigureAuditInput> {
        let file = measurement_file.as_ref()?;
        let labels = strip_figure_labels(body);
        let mut matched: Option<&crate::figure_measurements::FigureMeasurementRow> = None;
        for row in &file.figures {
            if labels.iter().any(|l| l == &row.figure_label) {
                if matched.is_some() {
                    return None;
                }
                matched = Some(row);
            }
        }
        Some(matched?.to_audit_input())
    };
    let source_map: HashMap<&str, &str> = stripped
        .iter()
        .map(|(rel, raw)| (rel.as_str(), raw.as_str()))
        .collect();
    let resolve_body = |rel: &str, body: &str| -> Option<String> {
        if figure_body_is_vector(body) {
            return Some(body.to_string());
        }
        let re = re_input_cmd()?;
        let base = rel.rsplit_once('/').map(|(dir, _)| dir).unwrap_or("");
        for cap in re.captures_iter(body) {
            let target = cap.get(1)?.as_str().trim();
            let mut candidates = Vec::new();
            if target.ends_with(".tex") || target.ends_with(".ltx") {
                candidates.push(target.to_string());
            } else {
                candidates.push(format!("{target}.tex"));
                candidates.push(target.to_string());
            }
            let with_base: Vec<String> = candidates
                .iter()
                .map(|c| {
                    if base.is_empty() {
                        c.clone()
                    } else {
                        format!("{base}/{c}")
                    }
                })
                .collect();
            for cand in with_base.into_iter().chain(candidates) {
                if let Some(found) = source_map.get(cand.as_str()) {
                    return Some((*found).to_string());
                }
            }
        }
        None
    };
    let mut inputs: Vec<(String, FigureAuditInput)> = Vec::new();
    for (rel, raw) in &stripped {
        for (env_name, span, body) in iter_latex_environments(raw, FLOAT_ENVS) {
            if !env_name.starts_with("figure") {
                continue;
            }
            let label = re_label_cmd()
                .and_then(|re| re.captures(body))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{rel}:{}", line_number_at_byte(raw, span.start)));
            let resolved_vec = resolve_body(rel, body);
            let effective_body = resolved_vec.as_deref().unwrap_or(body);
            let float_labels = strip_figure_labels(body);
            let audit_input = if let Some(measured_input) = lookup_verified_measurement(body) {
                if resolved_vec
                    .as_deref()
                    .is_none_or(|vec_body| !figure_body_is_vector(vec_body))
                {
                    measured_input
                } else if let Some(mut receipt_input) =
                    lookup_verified_receipt(rel, effective_body, &float_labels)
                {
                    if let Some(vec_body) =
                        resolved_vec.as_deref().filter(|b| figure_body_is_vector(b))
                    {
                        let vec_input = overview_figure_audit_input(vec_body);
                        for lbl in vec_input.labels {
                            if !receipt_input.labels.contains(&lbl) {
                                receipt_input.labels.push(lbl);
                            }
                        }
                        if !receipt_input.labels.is_empty() {
                            receipt_input.caption_dependent = Some(false);
                        }
                    }
                    receipt_input
                } else {
                    overview_figure_audit_input(resolved_vec.as_deref().unwrap_or(""))
                }
            } else if let Some(mut receipt_input) =
                lookup_verified_receipt(rel, effective_body, &float_labels)
            {
                if let Some(vec_body) = resolved_vec.as_deref().filter(|b| figure_body_is_vector(b))
                {
                    let vec_input = overview_figure_audit_input(vec_body);
                    for lbl in vec_input.labels {
                        if !receipt_input.labels.contains(&lbl) {
                            receipt_input.labels.push(lbl);
                        }
                    }
                    if !receipt_input.labels.is_empty() {
                        receipt_input.caption_dependent = Some(false);
                    }
                }
                receipt_input
            } else {
                overview_figure_audit_input(resolved_vec.as_deref().unwrap_or(""))
            };
            inputs.push((label, audit_input));
        }
    }
    if inputs.is_empty() {
        for asset in figures.iter().filter(|f| f.kind == "figure") {
            let name = if asset.label.is_empty() {
                asset
                    .asset_rel_path
                    .clone()
                    .unwrap_or_else(|| format!("figure{}", asset.index))
            } else {
                asset.label.clone()
            };
            let verified_opt = asset.asset_rel_path.as_deref().and_then(|rel_p| {
                if asset.label.trim().is_empty() {
                    return None;
                }
                let expected = [asset.label.as_str()];
                for (store_root, store) in &receipt_stores {
                    if let Some(entry) = crate::figure_audit_receipt::verified_receipt_for_asset(
                        store, store_root, rel_p, &expected,
                    ) {
                        return Some(entry.to_audit_input());
                    }
                }
                None
            });
            let entry_input = verified_opt.unwrap_or(FigureAuditInput {
                role: FigureRole::Other,
                box_count: None,
                concrete_examples: None,
                has_quantitative_values: None,
                labels: Vec::new(),
                label_budget_chars: None,
                is_decorative_only: false,
                prose_chars: None,
                caption_dependent: None,
                panel_width_fraction: None,
                panel_gutter_cm: None,
                panel_vertical_alignment: None,
                font_size_pt: None,
                palette: None,
                text_overlaps: None,
                graphic_overlaps: None,
                edge_clipped: None,
                t2i_assisted: None,
            });
            inputs.push((name, entry_input));
        }
    }
    audit_figures_with_style(&inputs)
}

/// Derive the honest per-paper submission verdict from existing check/review/venue/completeness gates.
#[allow(clippy::too_many_arguments)]
pub fn derive_submission_readiness(
    venue: Option<String>,
    year: Option<u32>,
    check_health: &PaperCheckHealth,
    compile_status: &str,
    has_source_checks: bool,
    venue_policy: Option<&VenueGateSummary>,
    figure_audit: &FigureAuditSummary,
    completeness_audit: Option<&tofu_research::research::paper_depth::ManuscriptCompletenessAudit>,
    user_override: Option<SubmissionOverride>,
) -> SubmissionReadiness {
    let blockers = check_health.open_blocker_count;
    let warnings = check_health.warning_count;
    let venue_errors = venue_policy.map_or(0, |gate| gate.errors.len());
    let venue_warnings = venue_policy.map_or(0, |gate| gate.warnings.len());
    let decision = normalize_review_decision(check_health.review_decision.as_deref());
    let simulated_review = simulated_review_from_health(check_health);
    let review_present = simulated_review.is_some();
    let evaluated = has_source_checks || review_present || venue_policy.is_some();
    let review_negative = matches!(decision, Some("reject" | "borderline_reject"));
    let review_score_without_decision =
        check_health.review_score.is_some() && check_health.review_decision.is_none();
    let venue_policy_clean =
        venue_policy.is_some_and(|gate| gate.passed == Some(true) && gate.errors.is_empty());
    let figure_gate_failed =
        !figure_audit.blocking_errors.is_empty() || !figure_audit.passed || !figure_audit.verified;
    let completeness_failed = completeness_audit
        .is_some_and(|c| c.active && (!c.passed || !c.blocking_errors.is_empty()));
    let completeness_warnings = completeness_audit.map_or(0, |c| c.warnings.len());
    let verdict = if !evaluated {
        "unknown"
    } else if blockers > 0
        || compile_status == "error"
        || venue_errors > 0
        || review_negative
        || figure_gate_failed
        || completeness_failed
    {
        "red"
    } else if venue.is_none()
        || venue_policy.is_none()
        || !venue_policy_clean
        || !check_health.passed_checks
        || warnings > 0
        || venue_warnings > 0
        || completeness_warnings > 0
        || decision.is_some_and(|dec| dec != "accept")
        || review_score_without_decision
    {
        "amber"
    } else {
        "green"
    };

    let mut blocking_gaps: Vec<String> = Vec::new();
    for issue in check_health
        .issues
        .iter()
        .filter(|iss| iss.severity == "error")
        .take(8)
        .map(|iss| iss.message.clone())
        .chain(
            venue_policy
                .into_iter()
                .flat_map(|gate| gate.errors.iter().take(8).cloned()),
        )
        .chain(figure_audit.blocking_errors.iter().take(8).cloned())
    {
        let clean = truncate_text(&issue, 240);
        if !clean.is_empty() && !blocking_gaps.contains(&clean) && blocking_gaps.len() < 16 {
            blocking_gaps.push(clean);
        }
    }
    // Completeness gaps (missing appendix / experiment evidence, body fill,
    // section anatomy) must survive even when other gates already filled the
    // general gap budget: they are the measured evidence of an unsubmittable
    // manuscript and can never be dropped from the shared acceptance brief.
    if let Some(comp) = completeness_audit.filter(|c| c.active) {
        for issue in &comp.blocking_errors {
            let clean = truncate_text(issue, 240);
            if !clean.is_empty() && !blocking_gaps.contains(&clean) {
                blocking_gaps.push(clean);
            }
        }
    }

    let mut reasons: Vec<String> = Vec::new();
    reasons.push(format!(
        "{blockers} blocking error(s), {warnings} warning(s) from source/LaTeX/review checks"
    ));
    reasons.push(format!(
        "compile_status={compile_status}; passed_checks={}",
        check_health.passed_checks
    ));
    if let Some(gate) = venue_policy {
        reasons.push(format!(
            "venue policy {} for {}: {} error(s), {} warning(s)",
            if gate.passed == Some(true) {
                "passed"
            } else {
                "failed"
            },
            gate.venue.as_deref().unwrap_or("venue"),
            gate.errors.len(),
            gate.warnings.len()
        ));
    } else if let Some(venue_name) = venue.as_deref() {
        reasons.push(format!(
            "venue policy gate unavailable for {venue_name} (compiled/source input required)"
        ));
    } else {
        reasons.push("no target venue specified; venue policy gate not evaluated".to_owned());
    }
    reasons.push(format!(
        "figure quality audit: status={}, checked={}, unverified={}, blocking_errors={}",
        figure_audit.status,
        figure_audit.checked_figures,
        figure_audit.unverified_figures,
        figure_audit.blocking_errors.len()
    ));
    if let Some(comp) = completeness_audit.filter(|c| c.active) {
        reasons.push(format!(
            "CCF-A completeness & section anatomy: passed={}, body_pages={:?}/{}, body_words={}, limitations={}w ({:.1}%), appendix_pages={:?} ({} secs, {}w), blocking_errors={}",
            comp.passed,
            comp.body_pages,
            comp.page_limit,
            comp.body_words,
            comp.limitations_words,
            comp.limitations_share_pct,
            comp.appendix_pages,
            comp.appendix_sections,
            comp.appendix_words,
            comp.blocking_errors.len()
        ));
    }
    if let Some(review) = &simulated_review {
        let parts = [
            review.venue.clone(),
            review.overall_score.clone(),
            review.decision.clone(),
        ]
        .into_iter()
        .flatten()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        reasons.push(if parts.is_empty() {
            "simulated review present (not a real reviewer verdict)".to_owned()
        } else {
            format!("simulated review (not a real reviewer verdict): {parts}")
        });
    }
    if let Some(user) = &user_override {
        if user.force_submit {
            reasons.push(format!(
                "user override: force_submit=true ({})",
                truncate_text(&user.reason, 160)
            ));
        }
    }

    let mut next_actions: Vec<String> = Vec::new();
    if blockers > 0 {
        let first = check_health
            .issues
            .iter()
            .find(|iss| iss.severity == "error")
            .map(|iss| truncate_text(&iss.message, 160))
            .unwrap_or_default();
        next_actions.push(if first.is_empty() {
            format!("Resolve {blockers} blocking check error(s) and re-run paper_audit.")
        } else {
            format!("Resolve {blockers} blocking check error(s); start with: {first}")
        });
    }
    if let Some(gate) = venue_policy {
        if let Some(first) = gate.errors.first() {
            next_actions.push(format!(
                "Fix venue conformance for {}: {}",
                gate.venue.as_deref().unwrap_or("target venue"),
                truncate_text(first, 160)
            ));
        }
    } else if venue.is_none() {
        next_actions.push(
            "Set the target venue (paper_frame venue or venue_hint) so venue policy gates can run."
                .to_owned(),
        );
    }
    if warnings > 0 || venue_warnings > 0 {
        let count = warnings + venue_warnings;
        next_actions.push(format!(
            "Review {count} warning(s) in Checks & Review and re-run paper_audit."
        ));
    }
    if figure_gate_failed {
        let first = figure_audit
            .blocking_errors
            .first()
            .map(|e| truncate_text(e, 160))
            .unwrap_or_else(|| {
                "Fix or verify the figure quality audit before submission.".to_string()
            });
        next_actions.push(format!("Fix figure quality gate: {first}"));
    }
    if completeness_failed {
        if let Some(comp) = completeness_audit {
            for fb in &comp.actionable_feedback {
                next_actions.push(format!(
                    "Fix CCF-A completeness gate: {}",
                    truncate_text(fb, 180)
                ));
            }
        }
    }
    if let Some(review) = &simulated_review {
        let weakness = review.weaknesses.first().cloned().or_else(|| {
            review
                .revision_plan
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned)
        });
        if let Some(weakness) = weakness {
            next_actions.push(format!(
                "Address simulated review weakness: {}",
                truncate_text(&weakness, 160)
            ));
        }
    }
    if !has_source_checks {
        next_actions.push(
            "Compile a current PDF with readable text and keep the LaTeX source so checks can run."
                .to_owned(),
        );
    }
    if user_override.as_ref().is_some_and(|user| user.force_submit) {
        next_actions.push(format!(
            "User override recorded: force submit while verdict stays {verdict}."
        ));
    }
    if verdict == "green" {
        let venue_label = venue.as_deref().unwrap_or("the target venue");
        next_actions.push(format!(
            "Ready for {venue_label}: run paper_audit once more before submission."
        ));
    }

    SubmissionReadiness {
        venue,
        year,
        verdict: verdict.to_owned(),
        reasons,
        blocking_gaps,
        next_actions,
        gate_summary: SubmissionGateSummary {
            blockers,
            warnings,
            passed_checks: check_health.passed_checks,
            compile_status: compile_status.to_owned(),
            has_source_checks,
            review_decision: check_health.review_decision.clone(),
        },
        venue_policy: venue_policy.cloned(),
        figure_audit: figure_audit.clone(),
        completeness_audit: completeness_audit.cloned(),
        pdf_layout_physics: None,
        simulated_review,
        multi_model_panel: None,
        user_override,
    }
}

/// Apply deterministic physical PDF layout & float-physics findings onto `SubmissionReadiness`.
pub fn apply_pdf_layout_physics_to_readiness(
    readiness: &mut SubmissionReadiness,
    physics: &crate::pdf_layout_physics::PdfLayoutPhysicsAudit,
) {
    if !physics.active {
        return;
    }
    readiness.pdf_layout_physics = Some(physics.clone());
    readiness.reasons.push(format!(
        "PDF physical layout & float physics: passed={}, pages={}, p_end={:?} (L={:.0}%/R={:.0}%), min_table_font={:?}pt, blocking_errors={}",
        physics.passed,
        physics.total_pages,
        physics.final_body_page,
        physics.final_body_left_fill.unwrap_or(0.0) * 100.0,
        physics.final_body_right_fill.unwrap_or(0.0) * 100.0,
        physics.min_table_font_pt,
        physics.blocking_errors.len(),
    ));
    if !physics.blocking_errors.is_empty() {
        for err in &physics.blocking_errors {
            let clean = truncate_text(err, 240);
            if !clean.is_empty() && !readiness.blocking_gaps.contains(&clean) {
                readiness.blocking_gaps.push(clean);
            }
        }
        readiness.verdict = "red".to_owned();
        if let Some(first) = physics.blocking_errors.first() {
            readiness.next_actions.insert(
                0,
                format!(
                    "Fix PDF physical layout defect: {}",
                    truncate_text(first, 180)
                ),
            );
        }
    } else if !physics.warnings.is_empty() && readiness.verdict == "green" {
        readiness.verdict = "amber".to_owned();
    }
}

/// Apply a SHA-256-verified multi-model CCF-A panel receipt onto an already-computed
/// `SubmissionReadiness` so panel acceptance, fatal flaws, missing references, and
/// non-linear next actions (`restart_from_scratch`, `upgrade_figures_and_visuals`, etc.)
/// govern the project showcase and Watchdog wakes directly.
pub fn apply_verified_panel_to_readiness(
    readiness: &mut SubmissionReadiness,
    panel: &tofu_research::research::iteration::MultiModelPanelReceipt,
) {
    // Callers already verify content-addressing, version freshness, venue and
    // manuscript binding; an incoherent or unknown-decision receipt never
    // governs acceptance even when passed directly.
    if panel.schema != tofu_research::research::iteration::PANEL_REVIEW_SCHEMA
        || panel.pdf_sha256.trim().is_empty()
        || !panel_receipt_is_coherent(panel)
    {
        return;
    }
    let summary = tofu_research::research::iteration::panel_receipt_summary_json(panel);
    readiness.multi_model_panel = Some(summary);
    readiness.gate_summary.review_decision = Some(panel.consensus_decision.clone());
    readiness.reasons.push(format!(
        "multi-model CCF-A panel ({}, {} independent model(s) across {} creator family(ies)): decision={}, AC={:.1}/{:.0}, mean={:.2}/{:.0}, accepted={}",
        panel.venue,
        panel.independent_model_count,
        panel.distinct_creator_families.len(),
        panel.consensus_decision,
        panel.ac_venue_overall,
        panel.acceptance_bar.scale_max,
        panel.mean_venue_overall,
        panel.acceptance_bar.scale_max,
        panel.accepted_ccfa,
    ));
    if !panel.accepted_ccfa {
        for gap in &panel.blocking_gaps {
            let clean = truncate_text(gap, 240);
            if !clean.is_empty() && !readiness.blocking_gaps.contains(&clean) {
                readiness.blocking_gaps.push(clean);
            }
        }
        let severe = !panel.fatal_flaws.is_empty()
            || panel.reject_reviewer_count > 0
            || matches!(
                normalize_review_decision(Some(&panel.consensus_decision)),
                Some("reject" | "borderline_reject")
            );
        if severe {
            readiness.verdict = "red".to_owned();
        } else if readiness.verdict == "green" || readiness.verdict == "unknown" {
            readiness.verdict = "amber".to_owned();
        }
        readiness.next_actions.insert(
            0,
            format!(
                "Multi-model CCF-A panel requires `{:?}` (rollback stage `{:?}`): {}",
                panel.next_action,
                panel.rollback_stage,
                truncate_text(&panel.rationale, 200)
            ),
        );
    }
}

/// Recompute only the review/check-derived fields while preserving the venue
/// policy gate, multi-model panel summary, and recorded user override.
pub fn recompute_submission_readiness(ms: &mut PaperManuscriptOverview) {
    let prev = ms.submission_readiness.clone();
    let mut next = derive_submission_readiness(
        prev.venue,
        prev.year,
        &ms.check_health,
        &ms.compile_status,
        ms.main_tex_path.is_some(),
        prev.venue_policy.as_ref(),
        &prev.figure_audit,
        prev.completeness_audit.as_ref(),
        prev.user_override,
    );
    next.multi_model_panel = prev.multi_model_panel;
    next.pdf_layout_physics = prev.pdf_layout_physics;
    ms.submission_readiness = next;
}

fn is_valid_pdf_header_inside(root: &Path, pdf_path: &Path) -> bool {
    if !is_safe_regular_file_under(root, pdf_path) {
        return false;
    }
    let Ok(mut file) = fs::File::open(pdf_path) else {
        return false;
    };
    let mut magic = [0u8; 5];
    file.read_exact(&mut magic).is_ok() && &magic == b"%PDF-"
}

fn find_bytes_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    haystack
        .get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

/// Pure-Rust fallback page-count extractor for PDF 1.5+ files whose `/Type /Pages`
/// object lives inside a FlateDecode `/ObjStm` compressed object stream (where raw
/// `/Type /Page` scanning returns 0/1). Bounded by `MAX_SYNCTEX_DECOMPRESSED_BYTES`.
fn pdf_page_count_from_objstm(bytes: &[u8]) -> Option<usize> {
    static PAGES_DICT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static COUNT_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let pages_dict_re = PAGES_DICT_RE
        .get_or_init(|| compile_regex(r"<<[^<>]*/Type\s*/Pages\b[^<>]*>>"))
        .as_ref()?;
    let count_re = COUNT_RE
        .get_or_init(|| compile_regex(r"/Count\s+(\d+)"))
        .as_ref()?;
    let mut best: usize = 0;
    let mut pos = 0usize;
    let mut total_decoded = 0usize;
    while let Some(objstm) = find_bytes_subslice(bytes, b"/ObjStm", pos) {
        let Some(stream_kw) = find_bytes_subslice(bytes, b"stream", objstm) else {
            break;
        };
        let mut ds = stream_kw + b"stream".len();
        if bytes.get(ds) == Some(&b'\r') && bytes.get(ds + 1) == Some(&b'\n') {
            ds += 2;
        } else if matches!(bytes.get(ds), Some(b'\n' | b'\r')) {
            ds += 1;
        }
        let Some(end_kw) = find_bytes_subslice(bytes, b"endstream", ds) else {
            break;
        };
        let budget = MAX_SYNCTEX_DECOMPRESSED_BYTES.saturating_sub(total_decoded);
        if budget == 0 {
            break;
        }
        let mut decoder = ZlibDecoder::new(&bytes[ds..end_kw]).take(budget as u64);
        let mut decoded = Vec::new();
        if decoder.read_to_end(&mut decoded).is_ok() {
            total_decoded += decoded.len();
            let text = String::from_utf8_lossy(&decoded);
            for m in pages_dict_re.find_iter(&text) {
                for cap in count_re.captures_iter(m.as_str()) {
                    if let Ok(n) = cap[1].parse::<usize>() {
                        best = best.max(n);
                    }
                }
            }
        }
        pos = end_kw + b"endstream".len();
    }
    (best > 0).then_some(best)
}

#[allow(clippy::too_many_arguments)]
fn resolve_compile_status_and_pages(
    asset_url_prefix: &str,
    retained: Option<&RetainedBuildHint>,
    workspace_pdf_rel: Option<&str>,
    workspace_pdf_mtime: Option<i64>,
    workspace_pdf_pages: Option<usize>,
    workspace_log: Option<&Path>,
    log_text: Option<&str>,
    log_errors: &[String],
    synctex: Option<&ParsedSyncTex>,
) -> (Option<String>, String, Option<i64>, usize) {
    match retained {
        Some(ret)
            if ret.status == "building" || ret.status == "running" || ret.status == "queued" =>
        {
            let fallback_url = ret
                .pdf_url
                .clone()
                .or_else(|| workspace_pdf_rel.map(|r| build_asset_url(asset_url_prefix, r)));
            let pages = ret
                .page_count
                .or_else(|| synctex.and_then(|s| usize::try_from(s.max_page).ok()))
                .or(workspace_pdf_pages)
                .unwrap_or(0);
            (
                fallback_url,
                "building".to_owned(),
                ret.compiled_at_ms.or(workspace_pdf_mtime),
                pages,
            )
        }
        Some(ret) if ret.status == "success" && ret.pdf_url.is_some() => {
            let use_workspace = match (workspace_pdf_mtime, ret.compiled_at_ms) {
                (Some(ws), Some(r_ms)) => ws > r_ms && workspace_pdf_pages.is_some(),
                _ => false,
            };
            if use_workspace {
                let url = workspace_pdf_rel.map(|r| build_asset_url(asset_url_prefix, r));
                let pages = synctex
                    .and_then(|s| usize::try_from(s.max_page).ok())
                    .filter(|&p| p > 0)
                    .or_else(|| pages_from_log_text(log_text).and_then(|n| usize::try_from(n).ok()))
                    .or(workspace_pdf_pages)
                    .unwrap_or(0);
                let status = if !log_errors.is_empty() {
                    "error"
                } else {
                    "compiled"
                };
                (url, status.to_owned(), workspace_pdf_mtime, pages)
            } else {
                let pages = ret
                    .page_count
                    .or_else(|| synctex.and_then(|s| usize::try_from(s.max_page).ok()))
                    .or(workspace_pdf_pages)
                    .unwrap_or(0);
                (
                    ret.pdf_url.clone(),
                    "compiled".to_owned(),
                    ret.compiled_at_ms,
                    pages,
                )
            }
        }
        Some(ret) if ret.status == "failed" || ret.status == "error" => {
            let fallback_url = workspace_pdf_rel
                .filter(|_| workspace_pdf_pages.is_some())
                .map(|r| build_asset_url(asset_url_prefix, r));
            (
                fallback_url,
                "error".to_owned(),
                ret.compiled_at_ms.or(workspace_pdf_mtime),
                workspace_pdf_pages.unwrap_or(0),
            )
        }
        _ => {
            if let (Some(rel), Some(pdf_pages)) = (workspace_pdf_rel, workspace_pdf_pages) {
                let pages = synctex
                    .and_then(|s| usize::try_from(s.max_page).ok())
                    .filter(|&p| p > 0)
                    .or_else(|| pages_from_log_text(log_text).and_then(|n| usize::try_from(n).ok()))
                    .unwrap_or(pdf_pages);
                let status = if !log_errors.is_empty() {
                    "error"
                } else {
                    "compiled"
                };
                (
                    Some(build_asset_url(asset_url_prefix, rel)),
                    status.to_owned(),
                    workspace_pdf_mtime,
                    pages,
                )
            } else if !log_errors.is_empty() {
                (
                    None,
                    "error".to_owned(),
                    workspace_log.and_then(file_mtime_ms),
                    0,
                )
            } else {
                (None, "source_only".to_owned(), None, 0)
            }
        }
    }
}

/// Match a retained build to a fallback PDF-only manuscript by its compiled
/// `main_file` (e.g. `paper/main.tex` -> `paper/main.pdf`).
fn retained_build_for_pdf<'a>(
    input: &'a PaperOverviewInput,
    pdf_rel: &str,
) -> Option<&'a RetainedBuildHint> {
    input.retained_builds.iter().find(|b| {
        let expected = Path::new(&b.main_file)
            .with_extension("pdf")
            .to_string_lossy()
            .replace('\\', "/");
        b.main_file == pdf_rel || expected == pdf_rel
    })
}

fn read_workspace_pdf_pages(
    canon_root: &Path,
    workspace_pdf: Option<&Path>,
    known_pages_from_aux: Option<usize>,
) -> Option<usize> {
    let p = workspace_pdf?;
    if let Some(pages) = known_pages_from_aux {
        return is_valid_pdf_header_inside(canon_root, p).then_some(pages);
    }
    let bytes = safe_read_file_inside(canon_root, p)?;
    if bytes.starts_with(b"%PDF-") {
        let pages = extract_pdf_text(&bytes).0;
        if pages <= 1 {
            Some(pdf_page_count_from_objstm(&bytes).unwrap_or(pages))
        } else {
            Some(pages)
        }
    } else {
        None
    }
}

fn record_build_dirs(canon_root: &Path, main_dir: &Path, recorder: &mut WatchRecorder) {
    recorder.record_dir(main_dir);
    for sub in BUILD_OUTPUT_SUBDIRS {
        if sub.is_empty() {
            continue;
        }
        let d = main_dir.join(sub);
        if fs::symlink_metadata(&d).is_ok_and(|m| m.file_type().is_dir()) {
            recorder.record_dir(&d);
        }
        if main_dir != canon_root {
            let rd = canon_root.join(sub);
            if fs::symlink_metadata(&rd).is_ok_and(|m| m.file_type().is_dir()) {
                recorder.record_dir(&rd);
            }
        }
    }
}

struct SummaryTexCandidate {
    brief: PaperBriefSummary,
    compiled_at_ms: Option<i64>,
    pdf_is_stale: bool,
    main_dir: PathBuf,
    sources: Vec<(String, String, Option<i64>)>,
    retained_error_count: usize,
    log_error_count: usize,
    log_text: Option<String>,
    workspace_pdf: Option<PathBuf>,
    /// Review score after applying any verified multi-model panel receipt, so
    /// the compact summary matches the full overview's primary review score.
    review_score: Option<String>,
}

fn analyze_tex_manuscript_summary_brief(
    input: &PaperOverviewInput,
    canon_root: &Path,
    main_file: &Path,
    artifacts: &(Option<PathBuf>, Option<PathBuf>, Option<PathBuf>),
    recorder: &mut WatchRecorder,
) -> Option<SummaryTexCandidate> {
    let main_rel = path_to_posix(canon_root, main_file)?;
    let main_dir = main_file.parent().unwrap_or(canon_root).to_path_buf();
    record_build_dirs(canon_root, &main_dir, recorder);
    let sources = expand_manuscript_sources(canon_root, main_file, recorder);
    if sources.is_empty() {
        return None;
    }

    let main_raw = &sources[0].1;
    let combined_raw_owned = (sources.len() > 1).then(|| {
        sources
            .iter()
            .map(|(_, raw, _)| raw.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    let title = extract_manuscript_title(
        main_raw,
        Some(combined_raw_owned.as_deref().unwrap_or(main_raw)),
    )
    .unwrap_or_else(|| {
        if main_rel.contains('/') {
            main_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&input.project_name)
                .to_owned()
        } else {
            input.project_name.clone()
        }
    });
    let venue_hint = detect_venue_hint(main_raw);
    let retained = input
        .retained_builds
        .iter()
        .find(|b| b.main_file == main_rel);
    let (workspace_pdf, workspace_log, _) = artifacts;
    if let Some(p) = workspace_pdf.as_deref() {
        recorder.record_file(p);
    }
    if let Some(l) = workspace_log.as_deref() {
        recorder.record_file(l);
    }
    // Skip `.synctex.gz` decompression and `overfull_boxes` in summary mode.
    let log_text = workspace_log
        .as_deref()
        .and_then(|p| safe_read_file_inside(canon_root, p))
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let log_errors = log_text
        .as_deref()
        .map(|t| extract_latex_errors(t, 12))
        .unwrap_or_default();
    let workspace_pdf_rel = workspace_pdf
        .as_deref()
        .and_then(|p| path_to_posix(canon_root, p));
    let workspace_pdf_mtime = workspace_pdf.as_deref().and_then(file_mtime_ms);
    let known_pages_from_aux = pages_from_log_text(log_text.as_deref())
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&p| p > 0);
    let workspace_pdf_pages =
        read_workspace_pdf_pages(canon_root, workspace_pdf.as_deref(), known_pages_from_aux);
    let graphicspaths = parse_graphicspaths(&sources);
    let newest_source_mtime =
        sources
            .iter()
            .filter_map(|(_, _, m)| *m)
            .max()
            .max(record_figure_asset_files(
                canon_root,
                &main_dir,
                &sources,
                &graphicspaths,
                recorder,
            ));
    let (pdf_url, compile_status, compiled_at_ms, page_count) = resolve_compile_status_and_pages(
        &input.asset_url_prefix,
        retained,
        workspace_pdf_rel.as_deref(),
        workspace_pdf_mtime,
        workspace_pdf_pages,
        workspace_log.as_deref(),
        log_text.as_deref(),
        &log_errors,
        None,
    );
    let pdf_is_stale = match (newest_source_mtime, compiled_at_ms) {
        (Some(src_ms), Some(pdf_ms)) => src_ms > pdf_ms + 1_000,
        _ => false,
    };
    Some(SummaryTexCandidate {
        brief: PaperBriefSummary {
            id: stable_manuscript_id(&main_rel),
            title,
            venue_hint,
            target_venue: None,
            compile_status,
            compiled_at_ms,
            pdf_is_stale,
            page_count,
            main_tex_path: Some(main_rel),
            pdf_url,
            verdict: "unknown".to_owned(),
            open_blocker_count: 0,
            panel_score: None,
            panel_scale_max: None,
            panel_decision: None,
            panel_accepted_ccfa: None,
            force_submit: false,
        },
        compiled_at_ms,
        pdf_is_stale,
        main_dir,
        sources,
        retained_error_count: retained.map_or(0, |r| r.error_messages.len()),
        log_error_count: log_errors.len(),
        log_text,
        workspace_pdf: workspace_pdf.clone(),
        review_score: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn analyze_tex_manuscript(
    input: &PaperOverviewInput,
    root: &Path,
    main_file: &Path,
    all_bibs: &[PathBuf],
    all_pdfs: &[PathBuf],
    precomputed_artifacts: Option<&(Option<PathBuf>, Option<PathBuf>, Option<PathBuf>)>,
    review_files: &[PathBuf],
    git_snapshot: Option<&GitRepoSnapshot>,
    include_recent_changes: bool,
    recorder: &mut WatchRecorder,
) -> Option<PaperManuscriptOverview> {
    let main_rel = path_to_posix(root, main_file)?;
    let main_dir = main_file.parent().unwrap_or(root);
    record_build_dirs(root, main_dir, recorder);
    let sources = expand_manuscript_sources(root, main_file, recorder);
    if sources.is_empty() {
        return None;
    }

    let combined_raw = sources
        .iter()
        .map(|(_, raw, _)| raw.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let main_raw = &sources[0].1;

    let title = extract_manuscript_title(main_raw, Some(&combined_raw)).unwrap_or_else(|| {
        if main_rel.contains('/') {
            main_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&input.project_name)
                .to_owned()
        } else {
            input.project_name.clone()
        }
    });
    let authors = extract_authors(main_raw);
    let venue_hint = detect_venue_hint(main_raw);

    let stripped_combined = strip_tex_comments(&combined_raw);
    let abstract_text = re_abstract_env()
        .and_then(|re| re.captures(&stripped_combined))
        .and_then(|c| c.get(1))
        .map(|m| clean_latex_prose(m.as_str()))
        .unwrap_or_default();

    let retained = input
        .retained_builds
        .iter()
        .find(|b| b.main_file == main_rel);
    let owned_artifacts;
    let (workspace_pdf, workspace_log, workspace_synctex) = match precomputed_artifacts {
        Some(a) => a,
        None => {
            owned_artifacts = find_compiled_artifacts(root, main_file, all_pdfs);
            &owned_artifacts
        }
    };
    if let Some(p) = workspace_pdf.as_deref() {
        recorder.record_file(p);
    }
    if let Some(l) = workspace_log.as_deref() {
        recorder.record_file(l);
    }
    if let Some(s) = workspace_synctex.as_deref() {
        recorder.record_file(s);
    }
    let synctex = workspace_synctex
        .as_deref()
        .and_then(|p| load_synctex(root, p));

    let log_text = workspace_log
        .as_deref()
        .and_then(|p| safe_read_file_inside(root, p))
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let log_errors = log_text
        .as_deref()
        .map(|t| extract_latex_errors(t, 12))
        .unwrap_or_default();
    let log_overfull = log_text.as_deref().map(overfull_boxes).unwrap_or_default();

    let workspace_pdf_rel = workspace_pdf
        .as_deref()
        .and_then(|p| path_to_posix(root, p));
    let workspace_pdf_mtime = workspace_pdf.as_deref().and_then(file_mtime_ms);
    let known_pages_from_aux = synctex
        .as_ref()
        .and_then(|s| usize::try_from(s.max_page).ok())
        .filter(|&p| p > 0)
        .or_else(|| {
            pages_from_log_text(log_text.as_deref())
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&p| p > 0)
        });
    let workspace_pdf_pages =
        read_workspace_pdf_pages(root, workspace_pdf.as_deref(), known_pages_from_aux);

    let graphicspaths = parse_graphicspaths(&sources);
    let newest_source_mtime =
        sources
            .iter()
            .filter_map(|(_, _, m)| *m)
            .max()
            .max(record_figure_asset_files(
                root,
                main_dir,
                &sources,
                &graphicspaths,
                recorder,
            ));

    // Decide authoritative PDF URL, compile status, timestamp, and page count.
    let (pdf_url, compile_status, compiled_at_ms, page_count) = resolve_compile_status_and_pages(
        &input.asset_url_prefix,
        retained,
        workspace_pdf_rel.as_deref(),
        workspace_pdf_mtime,
        workspace_pdf_pages,
        workspace_log.as_deref(),
        log_text.as_deref(),
        &log_errors,
        synctex.as_ref(),
    );

    let pdf_is_stale = match (newest_source_mtime, compiled_at_ms) {
        (Some(src_ms), Some(pdf_ms)) => src_ms > pdf_ms + 1_000,
        _ => false,
    };

    let (sections, body_word_count) =
        extract_sections_and_word_spans(&sources, synctex.as_ref(), page_count);
    let word_count = body_word_count.max(count_words(&clean_latex_prose(&combined_raw)));
    let figures = extract_figures_and_tables(
        root,
        main_dir,
        &sources,
        &sections,
        &graphicspaths,
        &input.asset_url_prefix,
        synctex.as_ref(),
        page_count,
        recorder,
    );
    let figure_count = figures.iter().filter(|f| f.kind == "figure").count();
    let table_count = figures.iter().filter(|f| f.kind == "table").count();

    let (citation_count, bib_entry_count, bib_texts) =
        collect_bibliography_and_citations(root, main_dir, &sources, all_bibs);

    // Deterministic quality checks (reusing `tex_diagnostics` + `bib_citations`).
    let tex_pairs: Vec<(String, String)> = sources
        .iter()
        .map(|(rel, raw, _)| (rel.clone(), raw.clone()))
        .collect();
    let citation_audit = audit_citations_from_texts(&tex_pairs, &bib_texts, &[]);
    let mut extra_rows: Vec<Value> = Vec::new();
    for f in &citation_audit {
        let code = f.get("code").and_then(Value::as_str).unwrap_or("");
        if matches!(code, "undefined_citation" | "undefined_reference") {
            extra_rows.push(f.clone());
        }
    }
    if include_recent_changes {
        let mut fig_dirs = vec![main_dir.to_path_buf(), root.to_path_buf()];
        for gp in &graphicspaths {
            fig_dirs.push(main_dir.join(gp));
        }
        for sub in FIGURE_SUBDIRS {
            fig_dirs.push(main_dir.join(sub));
        }
        extra_rows.extend(check_wide_figure_pdf_heights(root, &tex_pairs, &fig_dirs));
    }
    let check_val = run_pure_source_checks(&tex_pairs, &extra_rows);
    let mut issues: Vec<PaperCheckIssue> = Vec::new();

    if let Some(ret) = retained {
        for err in &ret.error_messages {
            issues.push(PaperCheckIssue {
                severity: "error".to_owned(),
                code: "build_error".to_owned(),
                message: err.clone(),
                source_file: main_rel.clone(),
                line: None,
                page_hint: None,
                source: "latex_log".to_owned(),
            });
        }
    }
    for err in &log_errors {
        issues.push(PaperCheckIssue {
            severity: "error".to_owned(),
            code: "latex_error".to_owned(),
            message: err.clone(),
            source_file: main_rel.clone(),
            line: None,
            page_hint: None,
            source: "latex_log".to_owned(),
        });
    }
    for ov in log_overfull.iter().take(6) {
        let file = ov
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&main_rel);
        let line = ov
            .get("lines")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let amount = ov.get("amount_pt").and_then(Value::as_f64).unwrap_or(0.0);
        let axis = ov.get("axis").and_then(Value::as_str).unwrap_or("h");
        issues.push(PaperCheckIssue {
            severity: "warning".to_owned(),
            code: format!("overfull_{axis}box"),
            message: format!("Overfull \\{axis}box ({amount:.1}pt overflow)"),
            source_file: file.to_owned(),
            line,
            page_hint: line.and_then(|ln| synctex_page_hint(synctex.as_ref(), file, ln)),
            source: "latex_log".to_owned(),
        });
    }

    if let Some(rows) = check_val.get("rows").and_then(Value::as_array) {
        for row in rows {
            let sev = row
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("info")
                .to_ascii_lowercase();
            let code = row
                .get("code")
                .or_else(|| row.get("rule"))
                .and_then(Value::as_str)
                .unwrap_or("paper_check");
            let msg = row
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if msg.is_empty() {
                continue;
            }
            let src_file = row
                .get("file")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let line = row
                .get("line")
                .and_then(Value::as_u64)
                .and_then(|n| usize::try_from(n).ok());
            let page_hint = line.and_then(|ln| synctex_page_hint(synctex.as_ref(), &src_file, ln));
            issues.push(PaperCheckIssue {
                severity: sev,
                code: code.to_owned(),
                message: msg.to_owned(),
                source_file: src_file,
                line,
                page_hint,
                source: "paper_check".to_owned(),
            });
        }
    }

    let parsed_review = parse_review_receipts(root, review_files, None);
    issues.extend(parsed_review.issues);

    // Sort blockers (`error`) ahead of `warning` and `info`.
    issues.sort_by_key(|iss| match iss.severity.as_str() {
        "error" => 0u8,
        "warning" => 1u8,
        _ => 2u8,
    });

    let open_blocker_count = issues.iter().filter(|i| i.severity == "error").count();
    let warning_count = issues.iter().filter(|i| i.severity == "warning").count();
    let manuscript_id = stable_manuscript_id(&main_rel);
    let figure_audit = audit_overview_figures_with_receipts(
        Some(root),
        Some(main_dir),
        Some(&main_rel),
        &graphicspaths,
        &sources,
        &figures,
        Some(recorder),
    );
    let meta = load_paper_meta_for(root, main_dir, &main_rel, recorder);
    let venue_sources: Vec<(String, String)> = sources
        .iter()
        .map(|(rel, raw, _)| (rel.clone(), raw.clone()))
        .collect();
    let aux_text = workspace_log
        .as_deref()
        .map(|p| p.with_extension("aux"))
        .and_then(|p| safe_read_file_inside(root, &p))
        .or_else(|| {
            let stem = Path::new(&main_rel).file_stem()?.to_str()?;
            safe_read_file_inside(root, &main_dir.join(format!("{stem}.aux")))
        })
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let pdf_plain_text = workspace_pdf
        .as_deref()
        .and_then(|p| safe_read_file_inside(root, p))
        .and_then(|bytes| crate::pdf_text::extract_manuscript_text(&bytes));
    let (submission_venue, submission_year, venue_policy, completeness_audit) = compute_venue_gate(
        &meta,
        venue_hint.as_deref(),
        main_raw,
        &venue_sources,
        log_text.as_deref(),
        aux_text.as_deref(),
        pdf_plain_text.as_deref(),
    );
    // Panel verification runs after venue resolution so a stale source version
    // or a switched target venue cannot apply an old acceptance receipt.
    let verified_panel = load_verified_panel_review(
        root,
        main_dir,
        workspace_pdf.as_deref(),
        pdf_is_stale,
        submission_venue.as_deref(),
        submission_year,
        Some(&main_rel),
        recorder,
    );
    let mut check_health = PaperCheckHealth {
        paper_hash: None,
        simulated_review: None,
        review_score: parsed_review.review_score,
        review_venue: parsed_review.review_venue.or_else(|| venue_hint.clone()),
        review_summary: parsed_review.review_summary,
        review_decision: parsed_review.review_decision,
        open_blocker_count,
        warning_count,
        passed_checks: open_blocker_count == 0 && compile_status != "error",
        issues,
        has_local_review_venue: parsed_review.has_local_review_venue,
        has_local_review_issues: parsed_review.has_local_review_issues,
    };
    if let Some(ref panel) = verified_panel {
        apply_panel_review_to_check_health(&mut check_health, panel);
    }
    let overrides = load_submission_overrides(root, recorder);
    let submission_policy =
        derive_overview_submission_policy(root, submission_venue.as_deref(), &authors);
    let mut submission_readiness = derive_submission_readiness(
        submission_venue.clone(),
        submission_year,
        &check_health,
        &compile_status,
        true,
        venue_policy.as_ref(),
        &figure_audit,
        completeness_audit.as_ref(),
        overrides.get(&manuscript_id).cloned(),
    );
    if let Some(pdf_abs) = workspace_pdf.as_deref() {
        let venue_for_phys = submission_venue
            .as_deref()
            .or(venue_hint.as_deref())
            .unwrap_or("");
        let page_lim = venue_policy
            .as_ref()
            .and_then(|v| v.page_limit)
            .or_else(|| completeness_audit.as_ref().map(|c| c.page_limit as u32))
            .unwrap_or(8);
        let body_end_p = completeness_audit
            .as_ref()
            .and_then(|c| c.body_pages)
            .map(|p| p as u32);
        let app_start_p = aux_text.as_deref().and_then(|aux| {
            let marker = "\\newlabel{tofu-pipeline-appendix-start}{{";
            let idx = aux.find(marker)?;
            let rest = &aux[idx + marker.len()..];
            let sep = rest.find("}{")?;
            let after_sep = &rest[sep + 2..];
            let end = after_sep.find('}')?;
            after_sep[..end].trim().parse::<u32>().ok()
        });
        if let Some(phys) = crate::pdf_layout_physics::audit_pdf_file_layout_physics(
            pdf_abs,
            venue_for_phys,
            page_lim,
            body_end_p,
            app_start_p,
        ) {
            apply_pdf_layout_physics_to_readiness(&mut submission_readiness, &phys);
        }
    }
    if let Some(ref panel) = verified_panel {
        apply_verified_panel_to_readiness(&mut submission_readiness, panel);
    }

    let recent_changes = if include_recent_changes {
        collect_recent_changes(git_snapshot, &sources, &sections)
    } else {
        PaperRecentChanges::default()
    };
    let reading_guide = if include_recent_changes {
        build_reading_guide(
            &main_rel,
            &abstract_text,
            &sources,
            &sections,
            &figures,
            &check_health,
            &recent_changes,
            page_count,
        )
    } else {
        Vec::new()
    };

    let mut source_files: Vec<PaperSourceFileInfo> = sources
        .iter()
        .enumerate()
        .map(|(i, (rel, raw, mtime))| PaperSourceFileInfo {
            path: rel.clone(),
            role: if i == 0 {
                "main".to_owned()
            } else {
                "section".to_owned()
            },
            line_count: raw.lines().count(),
            word_count: count_words(&clean_latex_prose(raw)),
            modified_at_ms: *mtime,
        })
        .collect();
    for (bib_rel, bib_text) in &bib_texts {
        if !bib_rel.is_empty() {
            let bib_path = root.join(bib_rel);
            recorder.record_file(&bib_path);
            source_files.push(PaperSourceFileInfo {
                path: bib_rel.clone(),
                role: "bibliography".to_owned(),
                line_count: bib_text.lines().count(),
                word_count: 0,
                modified_at_ms: file_mtime_ms(&bib_path),
            });
        }
    }

    Some(PaperManuscriptOverview {
        id: manuscript_id,
        title,
        authors,
        venue_hint,
        abstract_text,
        main_tex_path: Some(main_rel),
        source_files,
        pdf_rel_path: workspace_pdf_rel,
        pdf_url,
        compile_status,
        compiled_at_ms,
        pdf_is_stale,
        page_count,
        word_count,
        figure_count,
        table_count,
        citation_count,
        bib_entry_count,
        sections,
        figures,
        check_health,
        submission_readiness,
        submission_policy,
        recent_changes,
        reading_guide,
    })
}

fn analyze_pdf_only_manuscript(
    input: &PaperOverviewInput,
    root: &Path,
    pdf_path: &Path,
    all_bibs: &[PathBuf],
    review_files: &[PathBuf],
    git_snapshot: Option<&GitRepoSnapshot>,
    include_recent_changes: bool,
    recorder: &mut WatchRecorder,
) -> Option<PaperManuscriptOverview> {
    let bytes = safe_read_file_inside(root, pdf_path)?;
    if !bytes.starts_with(b"%PDF-") {
        return None;
    }
    let rel = path_to_posix(root, pdf_path)?;
    let (pages, extracted_text) = extract_pdf_text(&bytes);
    let mtime = file_mtime_ms(pdf_path);
    let retained = retained_build_for_pdf(input, &rel);
    let (pdf_url, compile_status, compiled_at_ms, page_count) = resolve_compile_status_and_pages(
        &input.asset_url_prefix,
        retained,
        Some(&rel),
        mtime,
        Some(pages),
        None,
        None,
        &[],
        None,
    );
    let title = pdf_path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.replace(['_', '-'], " "))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| input.project_name.clone());
    let abstract_text = first_sentences(&extracted_text, 3);
    let word_count = count_words(&extracted_text);

    let mut bib_entries = 0usize;
    for bib in all_bibs {
        if let Some(b_bytes) = safe_read_file_inside(root, bib) {
            let text = String::from_utf8_lossy(&b_bytes);
            let (entries, _) = parse_bib_entries(&text, MAX_BIB_ENTRIES);
            bib_entries += entries.len();
        }
    }

    let parsed_review = parse_review_receipts(root, review_files, None);
    let open_blocker_count = parsed_review
        .issues
        .iter()
        .filter(|i| i.severity == "error")
        .count();
    let warning_count = parsed_review
        .issues
        .iter()
        .filter(|i| i.severity == "warning")
        .count();
    let check_health = PaperCheckHealth {
        paper_hash: None,
        simulated_review: None,
        review_score: parsed_review.review_score,
        review_venue: parsed_review.review_venue,
        review_summary: parsed_review.review_summary,
        review_decision: parsed_review.review_decision,
        open_blocker_count,
        warning_count,
        // A PDF and even a reviewer rating cannot establish source checks.
        passed_checks: false,
        issues: parsed_review.issues,
        has_local_review_venue: parsed_review.has_local_review_venue,
        has_local_review_issues: parsed_review.has_local_review_issues,
    };
    let pdf_manuscript_id = stable_manuscript_id(&rel);
    let figure_audit = audit_overview_figures(&[], &[]);
    let overrides = load_submission_overrides(root, recorder);
    let submission_readiness = derive_submission_readiness(
        None,
        None,
        &check_health,
        &compile_status,
        false,
        None,
        &figure_audit,
        None,
        overrides.get(&pdf_manuscript_id).cloned(),
    );

    let recent_changes = if include_recent_changes {
        collect_recent_changes(git_snapshot, &[], &[])
    } else {
        PaperRecentChanges::default()
    };
    let reading_guide = if include_recent_changes {
        build_reading_guide(
            &rel,
            &abstract_text,
            &[],
            &[],
            &[],
            &check_health,
            &recent_changes,
            page_count,
        )
    } else {
        Vec::new()
    };

    Some(PaperManuscriptOverview {
        id: pdf_manuscript_id,
        title,
        authors: Vec::new(),
        venue_hint: None,
        abstract_text,
        main_tex_path: None,
        source_files: Vec::new(),
        pdf_url,
        pdf_rel_path: Some(rel),
        compile_status,
        compiled_at_ms,
        pdf_is_stale: false,
        page_count,
        word_count,
        figure_count: 0,
        table_count: 0,
        citation_count: bib_entries,
        bib_entry_count: bib_entries,
        sections: Vec::new(),
        figures: Vec::new(),
        check_health,
        submission_readiness,
        submission_policy: None,
        recent_changes,
        reading_guide,
    })
}

/// Automatically detect whether a project is paper-centric and extract its
/// complete showcase + 5-step Fast-Read Guide overview.
pub fn analyze_paper_project(input: &PaperOverviewInput) -> PaperProjectOverview {
    analyze_paper_project_with_manifest(input).0
}

/// Same as [`analyze_paper_project`], also returning the exact filesystem watch
/// manifest observed during analysis for TTL-free caller caching.
pub fn analyze_paper_project_with_manifest(
    input: &PaperOverviewInput,
) -> (PaperProjectOverview, ProjectWatchManifest) {
    let mut recorder = WatchRecorder::default();
    let overview = analyze_paper_project_inner(input, true, &mut recorder);
    if let Some(rel) = overview
        .manuscripts
        .first()
        .and_then(|m| m.pdf_rel_path.as_deref())
    {
        let primary_pdf = PathBuf::from(&overview.project_path).join(rel);
        recorder.record_file(&primary_pdf);
        recorder.primary_pdf = Some(primary_pdf);
    }
    (overview, recorder.finish())
}

/// Fast project summary scan for `/api/v4/paper/projects` that preserves every
/// [`PaperProjectSummary`] field while skipping unused work (`.synctex.gz`
/// decompression, `overfull_boxes`, section-tree/word-count/reading-guide
/// extraction, `.bib` parsing and `audit_citations_from_texts` for TeX papers,
/// git history, and primary-only metrics on secondary manuscripts).
pub fn analyze_paper_project_summary(input: &PaperOverviewInput) -> Option<PaperProjectSummary> {
    analyze_paper_project_summary_with_manifest(input).0
}

/// Same as [`analyze_paper_project_summary`], also returning the exact
/// filesystem watch manifest observed during analysis for TTL-free caller caching.
pub fn analyze_paper_project_summary_with_manifest(
    input: &PaperOverviewInput,
) -> (Option<PaperProjectSummary>, ProjectWatchManifest) {
    let mut recorder = WatchRecorder::default();
    let Ok(canon_root) = fs::canonicalize(&input.project_path) else {
        return (None, recorder.finish());
    };
    if !canon_root.is_dir() {
        return (None, recorder.finish());
    }
    let discovered = discover_paper_candidates(input, &canon_root, &mut recorder);
    let project_path_str = canon_root.to_string_lossy().into_owned();

    let declared_ids: HashSet<String> = discovered
        .main_tex_candidates
        .iter()
        .filter(|c| c.declared)
        .filter_map(|c| path_to_posix(&canon_root, &c.path).map(|rel| stable_manuscript_id(&rel)))
        .collect();
    let mut tex_candidates: Vec<SummaryTexCandidate> = Vec::new();
    for cand in &discovered.main_tex_candidates {
        if let Some(ms) = analyze_tex_manuscript_summary_brief(
            input,
            &canon_root,
            &cand.path,
            &cand.artifacts,
            &mut recorder,
        ) {
            tex_candidates.push(ms);
        }
    }

    if !tex_candidates.is_empty() {
        tex_candidates.sort_by_key(|m| {
            (
                u8::from(!declared_ids.contains(&m.brief.id)),
                compile_status_rank(&m.brief.compile_status),
                std::cmp::Reverse(m.compiled_at_ms.unwrap_or(0)),
            )
        });
        let manuscript_count = tex_candidates.len();
        let mut dir_counts: HashMap<PathBuf, usize> = HashMap::new();
        for cand in &tex_candidates {
            *dir_counts.entry(cand.main_dir.clone()).or_insert(0) += 1;
        }
        let mut manuscript_verdicts: Vec<&'static str> = Vec::new();
        for (idx, cand) in tex_candidates.iter_mut().enumerate() {
            let tex_pairs: Vec<(String, String)> = cand
                .sources
                .iter()
                .map(|(rel, raw, _)| (rel.clone(), raw.clone()))
                .collect();
            let check_val = run_pure_source_checks(&tex_pairs, &[]);
            let count_sev = |target: &str| -> usize {
                check_val
                    .get("rows")
                    .and_then(Value::as_array)
                    .map_or(0, |rows| {
                        rows.iter()
                            .filter(|row| {
                                row.get("severity")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| s.eq_ignore_ascii_case(target))
                                    && row
                                        .get("message")
                                        .and_then(Value::as_str)
                                        .is_some_and(|m| !m.trim().is_empty())
                            })
                            .count()
                    })
            };
            let siblings = dir_counts.get(&cand.main_dir).copied().unwrap_or(1);
            let parsed = parse_review_receipts(
                &canon_root,
                &local_receipts(
                    &discovered.review_files,
                    &cand.main_dir,
                    manuscript_count,
                    siblings,
                ),
                if idx == 0 {
                    input.cached_review.as_ref()
                } else {
                    None
                },
            );
            let review_error_count = parsed
                .issues
                .iter()
                .filter(|iss| iss.severity == "error")
                .count();
            let review_warning_count = parsed
                .issues
                .iter()
                .filter(|iss| iss.severity == "warning")
                .count();
            let blockers = cand.retained_error_count
                + cand.log_error_count
                + count_sev("error")
                + review_error_count;
            let warnings = count_sev("warning");
            let check_health = PaperCheckHealth {
                paper_hash: None,
                simulated_review: None,
                review_score: parsed.review_score,
                review_venue: parsed
                    .review_venue
                    .or_else(|| cand.brief.venue_hint.clone()),
                review_summary: parsed.review_summary,
                review_decision: parsed.review_decision,
                open_blocker_count: blockers,
                warning_count: warnings + review_warning_count,
                passed_checks: blockers == 0 && cand.brief.compile_status != "error",
                issues: parsed.issues,
                has_local_review_venue: parsed.has_local_review_venue,
                has_local_review_issues: parsed.has_local_review_issues,
            };
            let meta = load_paper_meta_for(
                &canon_root,
                &cand.main_dir,
                cand.brief.main_tex_path.as_deref().unwrap_or(""),
                &mut recorder,
            );
            let main_raw = cand
                .sources
                .first()
                .map(|(_, raw, _)| raw.as_str())
                .unwrap_or("");
            let cand_aux_text = cand
                .brief
                .main_tex_path
                .as_deref()
                .and_then(|rel| Path::new(rel).file_stem().and_then(|s| s.to_str()))
                .and_then(|stem| {
                    safe_read_file_inside(&canon_root, &cand.main_dir.join(format!("{stem}.aux")))
                })
                .map(|b| String::from_utf8_lossy(&b).into_owned());
            let cand_pdf_text = cand
                .workspace_pdf
                .as_deref()
                .and_then(|p| safe_read_file_inside(&canon_root, p))
                .and_then(|bytes| crate::pdf_text::extract_manuscript_text(&bytes));
            let (venue, year, venue_policy, cand_completeness) = compute_venue_gate(
                &meta,
                cand.brief.venue_hint.as_deref(),
                main_raw,
                &tex_pairs,
                cand.log_text.as_deref(),
                cand_aux_text.as_deref(),
                cand_pdf_text.as_deref(),
            );
            let overrides = load_submission_overrides(&canon_root, &mut recorder);
            let cand_graphicspaths = parse_graphicspaths(&cand.sources);
            let figure_audit = audit_overview_figures_with_receipts(
                Some(&canon_root),
                Some(&cand.main_dir),
                cand.brief.main_tex_path.as_deref(),
                &cand_graphicspaths,
                &cand.sources,
                &[],
                Some(&mut recorder),
            );
            let cand_panel = load_verified_panel_review(
                &canon_root,
                &cand.main_dir,
                cand.workspace_pdf.as_deref(),
                cand.pdf_is_stale,
                venue.as_deref(),
                year,
                cand.brief.main_tex_path.as_deref(),
                &mut recorder,
            );
            let mut check_health = check_health;
            if let Some(ref panel) = cand_panel {
                apply_panel_review_to_check_health(&mut check_health, panel);
            }
            cand.review_score = check_health.review_score.clone();
            let mut readiness = derive_submission_readiness(
                venue,
                year,
                &check_health,
                &cand.brief.compile_status,
                true,
                venue_policy.as_ref(),
                &figure_audit,
                cand_completeness.as_ref(),
                overrides.get(&cand.brief.id).cloned(),
            );
            if let Some(ref panel) = cand_panel {
                apply_verified_panel_to_readiness(&mut readiness, panel);
            }
            cand.brief.target_venue = readiness
                .venue
                .clone()
                .or_else(|| cand.brief.venue_hint.clone());
            cand.brief.verdict = readiness.verdict.clone();
            cand.brief.open_blocker_count = blockers;
            cand.brief.force_submit = readiness
                .user_override
                .as_ref()
                .is_some_and(|o| o.force_submit);
            if let Some(panel) = readiness
                .multi_model_panel
                .as_ref()
                .and_then(Value::as_object)
            {
                cand.brief.panel_score = panel
                    .get("mean_venue_overall")
                    .or_else(|| panel.get("ac_venue_overall"))
                    .and_then(Value::as_f64);
                cand.brief.panel_scale_max = panel.get("scale_max").and_then(Value::as_f64);
                cand.brief.panel_decision = panel
                    .get("consensus_decision")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                cand.brief.panel_accepted_ccfa =
                    panel.get("accepted_ccfa").and_then(Value::as_bool);
            }
            manuscript_verdicts.push(effective_submission_verdict(
                &readiness.verdict,
                &readiness.blocking_gaps,
            ));
        }
        let aggregated_verdict = aggregate_submission_verdicts(manuscript_verdicts);
        let papers: Vec<PaperBriefSummary> =
            tex_candidates.iter().map(|c| c.brief.clone()).collect();
        let primary = &tex_candidates[0];
        if let Some(pdf) = &primary.workspace_pdf {
            recorder.record_file(pdf);
            recorder.primary_pdf = Some(pdf.clone());
        }
        let stripped_sources: Vec<String> = primary
            .sources
            .iter()
            .map(|(_, raw, _)| strip_tex_comments(raw))
            .collect();
        let graphicspaths = parse_graphicspaths_stripped(&stripped_sources);
        let (figure_count, table_count) = count_figures_and_tables_summary(
            &canon_root,
            &primary.main_dir,
            &stripped_sources,
            &graphicspaths,
            &mut recorder,
        );
        let citation_count = count_unique_citations(&stripped_sources);
        // `audit_citations_from_texts` only emits warnings for `undefined_citation` /
        // `undefined_reference`, and `run_pure_source_checks` sorts errors ahead of
        // warnings before truncating, so skipping citation audit preserves `open_blocker_count`.
        let tex_pairs: Vec<(String, String)> = primary
            .sources
            .iter()
            .map(|(rel, raw, _)| (rel.clone(), raw.clone()))
            .collect();
        let check_val = run_pure_source_checks(&tex_pairs, &[]);
        let pure_check_errors = check_val
            .get("rows")
            .and_then(Value::as_array)
            .map_or(0, |rows| {
                rows.iter()
                    .filter(|row| {
                        row.get("severity")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                            && row
                                .get("message")
                                .and_then(Value::as_str)
                                .is_some_and(|m| !m.trim().is_empty())
                    })
                    .count()
            });
        let parsed_review = parse_review_receipts(
            &canon_root,
            &local_receipts(
                &discovered.review_files,
                &primary.main_dir,
                manuscript_count,
                tex_candidates
                    .iter()
                    .filter(|c| c.main_dir == primary.main_dir)
                    .count(),
            ),
            input.cached_review.as_ref(),
        );
        let review_errors = parsed_review
            .issues
            .iter()
            .filter(|i| i.severity == "error")
            .count();
        let open_blocker_count = primary.retained_error_count
            + primary.log_error_count
            + pure_check_errors
            + review_errors;
        let summary = PaperProjectSummary {
            project_id: input.project_id.clone(),
            project_path: project_path_str,
            project_name: input.project_name.clone(),
            manuscript_id: primary.brief.id.clone(),
            title: primary.brief.title.clone(),
            venue_hint: primary.brief.venue_hint.clone(),
            compile_status: primary.brief.compile_status.clone(),
            compiled_at_ms: primary.compiled_at_ms,
            pdf_is_stale: primary.pdf_is_stale,
            pdf_url: primary.brief.pdf_url.clone(),
            page_count: primary.brief.page_count,
            figure_count,
            table_count,
            citation_count,
            review_score: primary.review_score.clone(),
            open_blocker_count,
            verdict: aggregated_verdict.to_owned(),
            manuscript_count,
            excluded_aux_count: discovered.excluded_aux_count,
            papers,
        };
        return (Some(summary), recorder.finish());
    }

    // PDF-only fallback when no `.tex` with `\documentclass` was found.
    let non_fixture_bibs_present = discovered
        .bib_files
        .iter()
        .any(|p| path_to_posix(&canon_root, p).is_some_and(|rel| !is_fixture_rel_path(&rel)));
    let has_academic_signal = non_fixture_bibs_present
        || !discovered.review_files.is_empty()
        || !input.retained_builds.is_empty();
    if !has_academic_signal {
        return (None, recorder.finish());
    }
    let mut candidate_pdfs: Vec<PathBuf> = discovered
        .pdf_files
        .iter()
        .filter(|p| {
            path_to_posix(&canon_root, p).is_some_and(|rel| {
                let lower = rel.to_ascii_lowercase();
                !is_fixture_rel_path(&rel)
                    && !lower.contains("figures/")
                    && !lower.contains("figs/")
            })
        })
        .cloned()
        .collect();
    candidate_pdfs.sort_by_key(|p| std::cmp::Reverse(file_mtime_ms(p).unwrap_or(0)));
    let mut pdf_entries: Vec<(PaperBriefSummary, Option<i64>, PathBuf)> = Vec::new();
    for pdf in candidate_pdfs.into_iter().take(3) {
        recorder.record_file(&pdf);
        let Some(bytes) = safe_read_file_inside(&canon_root, &pdf) else {
            continue;
        };
        if !bytes.starts_with(b"%PDF-") {
            continue;
        }
        let Some(rel) = path_to_posix(&canon_root, &pdf) else {
            continue;
        };
        let (pages, _) = extract_pdf_text(&bytes);
        let mtime = file_mtime_ms(&pdf);
        let retained = retained_build_for_pdf(input, &rel);
        let (pdf_url, compile_status, compiled_at_ms, page_count) =
            resolve_compile_status_and_pages(
                &input.asset_url_prefix,
                retained,
                Some(&rel),
                mtime,
                Some(pages),
                None,
                None,
                &[],
                None,
            );
        let title = pdf
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.replace(['_', '-'], " "))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| input.project_name.clone());
        let brief = PaperBriefSummary {
            id: stable_manuscript_id(&rel),
            title,
            venue_hint: None,
            target_venue: None,
            compile_status,
            compiled_at_ms,
            pdf_is_stale: false,
            page_count,
            main_tex_path: None,
            pdf_url,
            verdict: "unknown".to_owned(),
            open_blocker_count: 0,
            panel_score: None,
            panel_scale_max: None,
            panel_decision: None,
            panel_accepted_ccfa: None,
            force_submit: false,
        };
        pdf_entries.push((brief, compiled_at_ms.or(mtime), pdf));
    }
    if pdf_entries.is_empty() {
        return (None, recorder.finish());
    }
    pdf_entries.sort_by_key(|(b, mtime, _)| {
        (
            compile_status_rank(&b.compile_status),
            std::cmp::Reverse(mtime.unwrap_or(0)),
        )
    });
    let mut bib_entries = 0usize;
    for bib in &discovered.bib_files {
        if let Some(b_bytes) = safe_read_file_inside(&canon_root, bib) {
            let text = String::from_utf8_lossy(&b_bytes);
            let (entries, _) = parse_bib_entries(&text, MAX_BIB_ENTRIES);
            bib_entries += entries.len();
        }
    }
    let parsed_review = parse_review_receipts(
        &canon_root,
        if pdf_entries.len() == 1 {
            &discovered.review_files
        } else {
            &[]
        },
        input.cached_review.as_ref(),
    );
    let open_blocker_count = parsed_review
        .issues
        .iter()
        .filter(|i| i.severity == "error")
        .count();
    let papers: Vec<PaperBriefSummary> = pdf_entries.iter().map(|(b, _, _)| b.clone()).collect();
    let manuscript_count = pdf_entries.len();
    let (primary_brief, primary_mtime, primary_pdf) = &pdf_entries[0];
    recorder.primary_pdf = Some(primary_pdf.clone());
    let summary = PaperProjectSummary {
        project_id: input.project_id.clone(),
        project_path: project_path_str,
        project_name: input.project_name.clone(),
        manuscript_id: primary_brief.id.clone(),
        title: primary_brief.title.clone(),
        venue_hint: None,
        compile_status: primary_brief.compile_status.clone(),
        compiled_at_ms: *primary_mtime,
        pdf_is_stale: false,
        pdf_url: primary_brief.pdf_url.clone(),
        page_count: primary_brief.page_count,
        figure_count: 0,
        table_count: 0,
        citation_count: bib_entries,
        review_score: parsed_review.review_score,
        open_blocker_count,
        verdict: aggregate_submission_verdicts(
            pdf_entries
                .iter()
                .map(|(b, _, _)| effective_submission_verdict(&b.verdict, &[])),
        )
        .to_owned(),
        manuscript_count,
        excluded_aux_count: discovered.excluded_aux_count,
        papers,
    };
    (Some(summary), recorder.finish())
}

fn compile_status_rank(status: &str) -> u8 {
    match status {
        "compiled" => 0,
        "building" => 1,
        "error" => 2,
        _ => 3,
    }
}

struct KeptTexCandidate {
    path: PathBuf,
    artifacts: (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>),
    declared: bool,
}

struct DiscoveredPaperCandidates {
    bib_files: Vec<PathBuf>,
    pdf_files: Vec<PathBuf>,
    review_files: Vec<PathBuf>,
    main_tex_candidates: Vec<KeptTexCandidate>,
    untracked_relevant_files: Vec<String>,
    excluded_aux_count: usize,
}

fn discover_paper_candidates(
    input: &PaperOverviewInput,
    canon_root: &Path,
    recorder: &mut WatchRecorder,
) -> DiscoveredPaperCandidates {
    let CollectedProjectFiles {
        tex_files,
        bib_files,
        pdf_files,
        review_files,
        untracked_relevant_files,
    } = collect_project_files(canon_root, recorder);

    // 1. Identify real LaTeX entrypoints (`\documentclass`) via bounded header reads,
    //    filtering out fixtures, standalone figure classes, auxiliary/template/backup
    //    trees, and bundled venue style-guide examples.
    struct TexCandidate {
        path: PathBuf,
        rel: String,
        parent_rel: String,
        norm_title: Option<String>,
        venue_key: Option<String>,
        has_pdf: bool,
        pdf_mtime_ms: i64,
        is_copy_dir: bool,
        declared: bool,
        artifacts: (Option<PathBuf>, Option<PathBuf>, Option<PathBuf>),
    }

    fn meta_declares_superseded(val: &Value) -> bool {
        let status_superseded = val
            .get("status")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .is_some_and(|s| {
                matches!(
                    s.as_str(),
                    "superseded" | "archived" | "deprecated" | "legacy"
                )
            });
        let has_superseded_by = val
            .get("superseded_by")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        status_superseded || has_superseded_by
    }

    fn resolve_meta_superseded_rels(
        canon_root: &Path,
        meta_dir: &Path,
        val: &Value,
    ) -> Vec<String> {
        let mut raw_entries: Vec<&str> = Vec::new();
        if let Some(single) = val.get("supersedes").and_then(Value::as_str) {
            raw_entries.push(single);
        } else if let Some(arr) = val.get("supersedes").and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    raw_entries.push(s);
                }
            }
        }
        let mut out = Vec::new();
        for raw in raw_entries {
            let cleaned = raw.trim();
            if cleaned.is_empty()
                || cleaned.starts_with('/')
                || cleaned.contains('\\')
                || cleaned.contains('\0')
            {
                continue;
            }
            if let Some((resolved, _)) =
                resolve_safe_regular_file(canon_root, &meta_dir.join(cleaned))
            {
                if let Some(rel) = path_to_posix(canon_root, &resolved) {
                    out.push(rel);
                }
            }
        }
        out
    }

    let mut meta_dirs: BTreeMap<PathBuf, Value> = BTreeMap::new();
    let mut declared_by_rel: BTreeMap<String, (PathBuf, Value)> = BTreeMap::new();
    let mut declared_entry_dirs: HashMap<String, HashSet<String>> = HashMap::new();
    let mut superseded_rels: HashSet<String> = HashSet::new();
    let mut superseded_dirs: HashSet<String> = HashSet::new();
    let mut record_meta = |dir: &Path| {
        if meta_dirs.contains_key(dir) {
            return;
        }
        let path = dir.join(".tofu_paper_meta.json");
        recorder.record_file(&path);
        let Some(bytes) = safe_read_file_inside(canon_root, &path) else {
            return;
        };
        let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
            return;
        };
        if !val.as_object().is_some_and(|obj| !obj.is_empty()) {
            return;
        }
        let meta_dir_rel = path_to_posix(canon_root, dir).unwrap_or_default();
        if meta_declares_superseded(&val) {
            if let Some((_, rel)) =
                crate::tex_diagnostics::resolve_declared_entry_tex(canon_root, dir, &val)
            {
                superseded_rels.insert(rel);
            } else {
                superseded_dirs.insert(meta_dir_rel);
            }
            meta_dirs.insert(dir.to_path_buf(), val);
            return;
        }
        if let Some((resolved, rel)) =
            crate::tex_diagnostics::resolve_declared_entry_tex(canon_root, dir, &val)
        {
            let entry_parent = rel
                .rsplit_once('/')
                .map(|(p, _)| p.to_owned())
                .unwrap_or_default();
            if entry_parent == meta_dir_rel {
                declared_entry_dirs
                    .entry(meta_dir_rel)
                    .or_default()
                    .insert(rel.clone());
            }
            declared_by_rel
                .entry(rel)
                .or_insert_with(|| (resolved, val.clone()));
        }
        for sup_rel in resolve_meta_superseded_rels(canon_root, dir, &val) {
            superseded_rels.insert(sup_rel);
        }
        meta_dirs.insert(dir.to_path_buf(), val);
    };
    record_meta(canon_root);
    for tex in &tex_files {
        let mut dir = tex.parent();
        while let Some(d) = dir {
            if !d.starts_with(canon_root) {
                break;
            }
            record_meta(d);
            if d == canon_root {
                break;
            }
            dir = d.parent();
        }
    }

    let mut raw_candidates: Vec<TexCandidate> = Vec::new();
    let mut excluded_aux_count: usize = 0;
    for tex in &tex_files {
        let Some(rel) = path_to_posix(canon_root, tex) else {
            continue;
        };
        let parent_rel = rel
            .rsplit_once('/')
            .map(|(dir, _)| dir.to_owned())
            .unwrap_or_default();
        let declared = declared_by_rel.contains_key(&rel);
        let Some(bytes) = safe_read_file_prefix_inside(canon_root, tex, MAX_TEX_HEADER_BYTES)
        else {
            continue;
        };
        let header = String::from_utf8_lossy(&bytes);
        let Some(doc_class) = extract_documentclass(&header) else {
            continue;
        };
        let extracted_title = extract_manuscript_title(&header, None);
        let excluded_by_meta = !declared
            && (superseded_rels.contains(&rel)
                || superseded_dirs.contains(&parent_rel)
                || declared_entry_dirs
                    .get(&parent_rel)
                    .is_some_and(|entries| !entries.contains(&rel)));
        if excluded_by_meta
            || (!declared
                && (is_fixture_rel_path(&rel)
                    || is_aux_manuscript_rel_path(&rel)
                    || NON_MANUSCRIPT_DOC_CLASSES.contains(&doc_class.as_str())
                    || is_bundled_template_tex(&rel, extracted_title.as_deref())))
        {
            excluded_aux_count += 1;
            continue;
        }
        let retained_ok = input.retained_builds.iter().any(|b| {
            b.main_file == rel && matches!(b.status.as_str(), "success" | "building" | "running")
        });
        let artifacts = find_compiled_artifacts(canon_root, tex, &pdf_files);
        let ws_mtime = artifacts.0.as_deref().and_then(file_mtime_ms).unwrap_or(0);
        let norm_title = extracted_title
            .as_deref()
            .map(normalize_title_key)
            .filter(|s| !s.is_empty());
        let venue_key = detect_venue_hint(&header).map(|v| v.to_ascii_lowercase());
        raw_candidates.push(TexCandidate {
            path: tex.clone(),
            is_copy_dir: is_copy_mirror_rel_path(&rel),
            declared,
            rel,
            parent_rel,
            norm_title,
            venue_key,
            has_pdf: retained_ok || artifacts.0.is_some(),
            pdf_mtime_ms: ws_mtime,
            artifacts,
        });
    }

    // Rank canonical manuscript paths ahead of mirrors, variant backups, and source-only copies.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct CandidateRank<'a> {
        declared_rank: u8,
        compiled_rank: u8,
        copy_rank: u8,
        paper_dir_rank: u8,
        variant_rank: u8,
        name_rank: u8,
        venue_rank: u8,
        depth: usize,
        pdf_mtime_desc: std::cmp::Reverse<i64>,
        rel: &'a str,
    }

    fn canonical_candidate_rank(c: &TexCandidate) -> CandidateRank<'_> {
        let declared_rank = u8::from(!c.declared);
        let compiled_rank = u8::from(!c.has_pdf);
        let copy_rank = u8::from(c.is_copy_dir);
        let paper_dir_rank = u8::from(
            c.rel.contains('/')
                && !c.rel.starts_with("paper/")
                && !c.rel.starts_with("papers/")
                && !c.rel.contains("/paper/"),
        );
        let base = c
            .rel
            .rsplit('/')
            .next()
            .unwrap_or(&c.rel)
            .to_ascii_lowercase();
        let variant_rank = u8::from(
            base.contains("_baseline")
                || base.contains("_old")
                || base.contains("_copy")
                || base.contains("_bak")
                || base.contains("_tmp"),
        );
        let name_rank = match base.as_str() {
            "main.tex" => 0,
            "paper.tex" | "manuscript.tex" => 1,
            _ => 2,
        };
        let venue_rank = u8::from(c.venue_key.is_none());
        let depth = c.rel.matches('/').count();
        CandidateRank {
            declared_rank,
            compiled_rank,
            copy_rank,
            paper_dir_rank,
            variant_rank,
            name_rank,
            venue_rank,
            depth,
            pdf_mtime_desc: std::cmp::Reverse(c.pdf_mtime_ms),
            rel: c.rel.as_str(),
        }
    }

    raw_candidates.sort_by(|a, b| canonical_candidate_rank(a).cmp(&canonical_candidate_rank(b)));

    // Deduplicate copies sharing the exact same normalized title while preserving
    // distinct explicit-venue editions (e.g., ICML `paper/main.tex` alongside
    // ACL `paper/acl2027/main.tex`) in separate canonical directories.
    let mut kept_candidates: Vec<TexCandidate> = Vec::with_capacity(raw_candidates.len());
    let has_declared_entries = !declared_by_rel.is_empty();
    for cand in raw_candidates {
        let is_dup = if cand.declared {
            false
        } else if cand.is_copy_dir && has_declared_entries {
            true
        } else if let Some(ref nt) = cand.norm_title {
            kept_candidates.iter().any(|prev| {
                if prev.norm_title.as_deref() != Some(nt.as_str()) {
                    return false;
                }
                let same_or_untagged_venue = match (&prev.venue_key, &cand.venue_key) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                };
                same_or_untagged_venue
                    || prev.parent_rel == cand.parent_rel
                    || prev.is_copy_dir
                    || cand.is_copy_dir
            })
        } else {
            false
        };
        if is_dup {
            excluded_aux_count += 1;
        } else {
            kept_candidates.push(cand);
        }
    }

    DiscoveredPaperCandidates {
        bib_files,
        pdf_files,
        review_files,
        main_tex_candidates: kept_candidates
            .into_iter()
            .map(|c| KeptTexCandidate {
                path: c.path,
                artifacts: c.artifacts,
                declared: c.declared,
            })
            .collect(),
        untracked_relevant_files,
        excluded_aux_count,
    }
}

fn analyze_paper_project_inner(
    input: &PaperOverviewInput,
    include_recent_changes: bool,
    recorder: &mut WatchRecorder,
) -> PaperProjectOverview {
    let project_path_str = input.project_path.to_string_lossy().into_owned();
    let Ok(canon_root) = fs::canonicalize(&input.project_path) else {
        return PaperProjectOverview {
            project_id: input.project_id.clone(),
            project_path: project_path_str,
            project_name: input.project_name.clone(),
            is_paper_project: false,
            primary_manuscript_id: None,
            manuscripts: Vec::new(),
            excluded_aux_count: 0,
            scanned_at_ms: input.now_ms,
        };
    };

    if !canon_root.is_dir() {
        return PaperProjectOverview {
            project_id: input.project_id.clone(),
            project_path: project_path_str,
            project_name: input.project_name.clone(),
            is_paper_project: false,
            primary_manuscript_id: None,
            manuscripts: Vec::new(),
            excluded_aux_count: 0,
            scanned_at_ms: input.now_ms,
        };
    }

    let discovered = discover_paper_candidates(input, &canon_root, recorder);
    let bib_files = discovered.bib_files;
    let pdf_files = discovered.pdf_files;
    let review_files = discovered.review_files;
    let excluded_aux_count = discovered.excluded_aux_count;

    let git_snapshot = if include_recent_changes
        && (!discovered.main_tex_candidates.is_empty()
            || !bib_files.is_empty()
            || !review_files.is_empty()
            || !input.retained_builds.is_empty())
    {
        let snap = capture_git_repo_snapshot(&canon_root, &discovered.untracked_relevant_files);
        if let Some(ref s) = snap {
            recorder.captured_git_snapshot = true;
            recorder.git_status_digest = s.status_digest;
            for (rel, _, _) in &s.changed {
                recorder.record_file(&canon_root.join(rel));
            }
        }
        snap
    } else {
        None
    };

    let declared_ids: HashSet<String> = discovered
        .main_tex_candidates
        .iter()
        .filter(|c| c.declared)
        .filter_map(|c| path_to_posix(&canon_root, &c.path).map(|rel| stable_manuscript_id(&rel)))
        .collect();
    let mut manuscripts: Vec<PaperManuscriptOverview> = Vec::new();
    for cand in &discovered.main_tex_candidates {
        if let Some(ms) = analyze_tex_manuscript(
            input,
            &canon_root,
            &cand.path,
            &bib_files,
            &pdf_files,
            Some(&cand.artifacts),
            &local_receipts(
                &review_files,
                cand.path.parent().unwrap_or(&canon_root),
                discovered.main_tex_candidates.len(),
                discovered
                    .main_tex_candidates
                    .iter()
                    .filter(|c| c.path.parent() == cand.path.parent())
                    .count(),
            ),
            git_snapshot.as_ref(),
            include_recent_changes,
            recorder,
        ) {
            manuscripts.push(ms);
        }
    }

    // 2. If no `.tex` with `\documentclass` was found, still detect academic paper workspaces
    //    when a `.bib` file or review receipt or retained paper build coexists with a real PDF.
    if manuscripts.is_empty() {
        let non_fixture_bibs: Vec<&PathBuf> = bib_files
            .iter()
            .filter(|p| path_to_posix(&canon_root, p).is_some_and(|rel| !is_fixture_rel_path(&rel)))
            .collect();
        let has_academic_signal = !non_fixture_bibs.is_empty()
            || !review_files.is_empty()
            || !input.retained_builds.is_empty();
        if has_academic_signal {
            let mut candidate_pdfs: Vec<PathBuf> = pdf_files
                .iter()
                .filter(|p| {
                    path_to_posix(&canon_root, p).is_some_and(|rel| {
                        let lower = rel.to_ascii_lowercase();
                        !is_fixture_rel_path(&rel)
                            && !lower.contains("figures/")
                            && !lower.contains("figs/")
                    })
                })
                .cloned()
                .collect();
            candidate_pdfs.sort_by_key(|p| std::cmp::Reverse(file_mtime_ms(p).unwrap_or(0)));
            let single_pdf = candidate_pdfs.len() == 1;
            for pdf in candidate_pdfs.into_iter().take(3) {
                if let Some(ms) = analyze_pdf_only_manuscript(
                    input,
                    &canon_root,
                    &pdf,
                    &bib_files,
                    if single_pdf { &review_files } else { &[] },
                    git_snapshot.as_ref(),
                    include_recent_changes,
                    recorder,
                ) {
                    manuscripts.push(ms);
                }
            }
        }
    }

    // A declared submission entry is always primary; otherwise prefer a compiled
    // manuscript when multiple manuscripts exist.
    manuscripts.sort_by_key(|m| {
        (
            u8::from(!declared_ids.contains(&m.id)),
            compile_status_rank(&m.compile_status),
            std::cmp::Reverse(m.compiled_at_ms.unwrap_or(0)),
        )
    });

    let is_paper_project = !manuscripts.is_empty();
    let primary_manuscript_id = manuscripts.first().map(|m| m.id.clone());
    if let (Some(primary), Some(hint)) = (manuscripts.first_mut(), input.cached_review.as_ref()) {
        apply_manuscript_review(primary, hint);
    }
    // Derive `scanned_at_ms` deterministically from the newest manuscript/source/commit
    // timestamp so unchanged projects produce a stable ETag for conditional GET (`304`).
    let latest_content_ms = manuscripts
        .iter()
        .flat_map(|m| {
            m.compiled_at_ms
                .into_iter()
                .chain(m.source_files.iter().filter_map(|f| f.modified_at_ms))
                .chain(
                    m.recent_changes
                        .changed_files
                        .iter()
                        .filter_map(|f| f.modified_at_ms),
                )
                .chain(
                    m.recent_changes
                        .recent_commits
                        .iter()
                        .filter_map(|c| c.timestamp_ms),
                )
        })
        .max()
        .unwrap_or(0);

    PaperProjectOverview {
        project_id: input.project_id.clone(),
        project_path: canon_root.to_string_lossy().into_owned(),
        project_name: input.project_name.clone(),
        is_paper_project,
        primary_manuscript_id,
        manuscripts,
        excluded_aux_count,
        scanned_at_ms: latest_content_ms,
    }
}

/// Convert a full [`PaperProjectOverview`] into a compact [`PaperProjectSummary`]
/// suitable for Paper Mode's project quick-switcher.
pub fn summarize_paper_project(overview: &PaperProjectOverview) -> Option<PaperProjectSummary> {
    if !overview.is_paper_project {
        return None;
    }
    let primary = overview.manuscripts.first()?;
    let papers = overview
        .manuscripts
        .iter()
        .map(|m| {
            let panel = m
                .submission_readiness
                .multi_model_panel
                .as_ref()
                .and_then(Value::as_object);
            PaperBriefSummary {
                id: m.id.clone(),
                title: m.title.clone(),
                venue_hint: m.venue_hint.clone(),
                target_venue: m
                    .submission_readiness
                    .venue
                    .clone()
                    .or_else(|| m.venue_hint.clone()),
                compile_status: m.compile_status.clone(),
                compiled_at_ms: m.compiled_at_ms,
                pdf_is_stale: m.pdf_is_stale,
                page_count: m.page_count,
                main_tex_path: m.main_tex_path.clone(),
                pdf_url: m.pdf_url.clone(),
                verdict: m.submission_readiness.verdict.clone(),
                open_blocker_count: m.check_health.open_blocker_count,
                panel_score: panel.and_then(|p| {
                    p.get("mean_venue_overall")
                        .or_else(|| p.get("ac_venue_overall"))
                        .and_then(Value::as_f64)
                }),
                panel_scale_max: panel.and_then(|p| p.get("scale_max").and_then(Value::as_f64)),
                panel_decision: panel.and_then(|p| {
                    p.get("consensus_decision")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
                panel_accepted_ccfa: panel
                    .and_then(|p| p.get("accepted_ccfa").and_then(Value::as_bool)),
                force_submit: m
                    .submission_readiness
                    .user_override
                    .as_ref()
                    .is_some_and(|o| o.force_submit),
            }
        })
        .collect();
    Some(PaperProjectSummary {
        project_id: overview.project_id.clone(),
        project_path: overview.project_path.clone(),
        project_name: overview.project_name.clone(),
        manuscript_id: primary.id.clone(),
        title: primary.title.clone(),
        venue_hint: primary.venue_hint.clone(),
        compile_status: primary.compile_status.clone(),
        compiled_at_ms: primary.compiled_at_ms,
        pdf_is_stale: primary.pdf_is_stale,
        pdf_url: primary.pdf_url.clone(),
        page_count: primary.page_count,
        figure_count: primary.figure_count,
        table_count: primary.table_count,
        citation_count: primary.citation_count,
        review_score: primary.check_health.review_score.clone(),
        open_blocker_count: primary.check_health.open_blocker_count,
        verdict: aggregate_submission_verdicts(overview.manuscripts.iter().map(|m| {
            effective_submission_verdict(
                &m.submission_readiness.verdict,
                &m.submission_readiness.blocking_gaps,
            )
        }))
        .to_owned(),
        manuscript_count: overview.manuscripts.len(),
        excluded_aux_count: overview.excluded_aux_count,
        papers,
    })
}

/// Deduplicated sorted map of allowed workspace asset extensions to MIME types.
pub fn paper_asset_mime_type(rel_path: &str) -> Option<&'static str> {
    let ext = Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    let table: BTreeMap<&str, &str> = BTreeMap::from([
        ("pdf", "application/pdf"),
        ("png", "image/png"),
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("webp", "image/webp"),
        ("svg", "image/svg+xml"),
        ("gif", "image/gif"),
        ("tex", "text/plain; charset=utf-8"),
        ("ltx", "text/plain; charset=utf-8"),
        ("bib", "text/plain; charset=utf-8"),
        ("log", "text/plain; charset=utf-8"),
    ]);
    let mut allowed: BTreeSet<&str> = BTreeSet::new();
    for &k in table.keys() {
        allowed.insert(k);
    }
    if !allowed.contains(ext.as_str()) {
        return None;
    }
    table.get(ext.as_str()).copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    use tempfile::TempDir;

    fn sample_pdf_bytes(pages: usize) -> Vec<u8> {
        let mut out = b"%PDF-1.5\n/Type /Pages\n".to_vec();
        for i in 1..=pages {
            out.extend_from_slice(format!("/Type /Page\n(Sample page {i} content)\n").as_bytes());
        }
        out
    }

    #[test]
    fn non_paper_code_repo_is_not_detected_as_paper_project() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .expect("write");
        fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
        fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").expect("write");
        // Even a test fixture `.tex` under `tests/fixtures/` must not false-positive.
        fs::create_dir_all(tmp.path().join("tests/fixtures")).expect("mkdir");
        fs::write(
            tmp.path().join("tests/fixtures/sample.tex"),
            "\\documentclass{article}\n\\begin{document}Fixture\\end{document}\n",
        )
        .expect("write");

        let overview = analyze_paper_project(&PaperOverviewInput {
            project_id: stable_project_id("demo"),
            project_path: tmp.path().to_path_buf(),
            project_name: "demo".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=demo&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        });

        assert!(!overview.is_paper_project);
        assert!(overview.manuscripts.is_empty());
        assert!(summarize_paper_project(&overview).is_none());
    }

    #[test]
    fn detects_latex_manuscript_extracts_vitality_figures_checks_and_reading_guide() {
        let tmp = TempDir::new().expect("tempdir");
        fs::create_dir_all(tmp.path().join("sections")).expect("mkdir");
        fs::create_dir_all(tmp.path().join("figures")).expect("mkdir");
        fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir");

        fs::write(
            tmp.path().join("main.tex"),
            r#"
\documentclass{article}
\usepackage{neurips_2026}
\graphicspath{{figures/}}
\title{FlashPaper: Rapid Structured Paper Understanding}
\author{Alice Smith \and Bob Chen\thanks{Equal contribution}}
\begin{document}
\maketitle
\begin{abstract}
We propose FlashPaper, a deterministic pipeline that extracts paper structure, visual figures, and a five-step fast-read roadmap directly from LaTeX manuscripts. Across 120 research repositories, FlashPaper cuts orientation time by 64\%.
\end{abstract}
\section{Introduction}\label{sec:intro}
Reading active manuscripts during multi-agent iteration is hard. Our contributions are:
\begin{itemize}
\item Automatic zero-config detection of academic paper projects.
\item Deterministic 5-step fast-read roadmap linked to exact PDF pages and source lines.
\end{itemize}
\input{sections/method}
\input{sections/experiments}
\bibliography{refs}
\end{document}
"#,
        )
        .expect("write main.tex");

        fs::write(
            tmp.path().join("sections/method.tex"),
            r#"
\section{Method}\label{sec:method}
FlashPaper parses the LaTeX AST and SyncTeX geometry in pure Rust \cite{smith2025}.
\subsection{Graph Projection}
We project sections, captions, and citations into a unified overview.
\begin{figure}[t]
\centering
\includegraphics[width=0.9\textwidth]{arch}
\caption{Overview of the FlashPaper architecture connecting projects to Paper Mode.}
\label{fig:arch}
\end{figure}
"#,
        )
        .expect("write method.tex");

        fs::write(
            tmp.path().join("sections/experiments.tex"),
            r#"
\section{Experiments}\label{sec:exp}
We evaluate FlashPaper against manual navigation \cite{missing_ref_2026}.
\begin{table}[t]
\caption{Main benchmark results comparing orientation latency across tasks.}
\label{tab:main}
\begin{tabular}{lr}
Method & Latency \\
FlashPaper & 2.8 min \\
\end{tabular}
\end{table}
"#,
        )
        .expect("write experiments.tex");

        fs::write(
            tmp.path().join("refs.bib"),
            r#"
@inproceedings{smith2025,
  title={Prior Paper Tooling},
  author={Smith, Alice},
  year={2025}
}
"#,
        )
        .expect("write refs.bib");

        // Minimal PNG header + compiled PDF + SyncTeX gz + review receipt
        fs::write(tmp.path().join("figures/arch.png"), b"\x89PNG\r\n\x1a\n").expect("write png");
        fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(9)).expect("write pdf");

        let synctex_raw = "SyncTeX Version:1\nInput:1:main.tex\nInput:2:sections/method.tex\nInput:3:sections/experiments.tex\n{1\nh1,10:0,0:100,100,0\n}\n{3\nh2,2:0,0:100,100,0\nh2,7:0,0:100,100,0\n}\n{6\nh3,2:0,0:100,100,0\nh3,5:0,0:100,100,0\n}\n";
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(synctex_raw.as_bytes()).expect("gz write");
        let gz_bytes = enc.finish().expect("gz finish");
        fs::write(tmp.path().join("main.synctex.gz"), gz_bytes).expect("write synctex");

        fs::write(
            tmp.path().join(".tofu/paper_review.json"),
            r#"{"venue":"NeurIPS","overall_rating":"7/10","summary":"Strong engineering and clear motivation.","blockers":["Fix missing citation missing_ref_2026 before camera ready."]}"#,
        )
        .expect("write review");

        let overview = analyze_paper_project(&PaperOverviewInput {
            project_id: "abc123".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "flashpaper".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=abc123&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        });

        assert!(overview.is_paper_project);
        assert_eq!(overview.manuscripts.len(), 1);
        let ms = &overview.manuscripts[0];
        assert_eq!(ms.title, "FlashPaper: Rapid Structured Paper Understanding");
        assert_eq!(ms.authors, vec!["Alice Smith", "Bob Chen"]);
        assert_eq!(ms.venue_hint.as_deref(), Some("NeurIPS"));
        assert_eq!(ms.compile_status, "compiled");
        assert_eq!(ms.page_count, 6); // SyncTeX max_page = 6
        assert_eq!(ms.figure_count, 1);
        assert_eq!(ms.table_count, 1);
        assert_eq!(ms.citation_count, 2);
        assert_eq!(ms.bib_entry_count, 1);
        assert!(ms.pdf_url.as_deref().unwrap_or("").contains("main.pdf"));

        // Figure resolved with exact SyncTeX page 3 and previewable URL
        let fig = ms
            .figures
            .iter()
            .find(|f| f.kind == "figure")
            .expect("figure");
        assert_eq!(fig.label, "fig:arch");
        assert!(fig.previewable);
        assert_eq!(fig.page_hint, Some(3));
        assert!(fig.file_url.as_deref().unwrap_or("").contains("arch.png"));

        // Table resolved with exact SyncTeX page 6
        let tab = ms
            .figures
            .iter()
            .find(|f| f.kind == "table")
            .expect("table");
        assert_eq!(tab.label, "tab:main");
        assert_eq!(tab.page_hint, Some(6));

        // 5-step Fast-Read Guide populated with exact anchors & page hints
        assert_eq!(ms.reading_guide.len(), 5);
        assert_eq!(ms.reading_guide[0].id, "problem_and_claims");
        assert_eq!(ms.reading_guide[0].page_hint, Some(1));
        assert!(ms.reading_guide[0].bullets.len() >= 2);
        assert_eq!(ms.reading_guide[1].id, "method_and_figures");
        assert_eq!(ms.reading_guide[1].page_hint, Some(3));
        assert_eq!(ms.reading_guide[1].section_anchor, "sec:method");
        assert_eq!(ms.reading_guide[2].id, "results_and_tables");
        assert_eq!(ms.reading_guide[2].page_hint, Some(6));
        assert_eq!(ms.reading_guide[3].id, "recent_iteration");
        assert_eq!(ms.reading_guide[4].id, "open_review_items");
        assert_eq!(ms.reading_guide[4].status, "attention");
        assert_eq!(ms.check_health.review_score.as_deref(), Some("7/10"));
        assert!(ms.check_health.open_blocker_count >= 1);
    }

    #[test]
    fn guide_does_not_invent_checks_or_experiments() {
        let tmp = TempDir::new().unwrap();
        let input = PaperOverviewInput {
            project_id: "guide".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "guide".to_owned(),
            asset_url_prefix: "/assets/".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 0,
        };
        fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(4)).unwrap();
        fs::write(tmp.path().join("refs.bib"), "").unwrap();
        let pdf = analyze_paper_project(&input);
        let paper = &pdf.manuscripts[0];
        assert!(!paper.check_health.passed_checks);
        assert_eq!(paper.reading_guide[4].status, "empty");

        let write = |body: &str| {
            let tex = format!("\\documentclass{{article}}\n\\title{{Theory}}\n\\begin{{document}}\n{body}\n\\end{{document}}\n");
            fs::write(tmp.path().join("paper.tex"), tex).unwrap();
            analyze_paper_project(&input)
        };
        let math = write(
            r"% \begin{abstract}ignored\end{abstract}
\begin{abstract}We learn $\frac{a_i}{b^2}$ and \(\alpha \leq x\).\end{abstract}
\section{Introduction} A question.
\section{Method}\label{sec:m} We use \[\sum_{i=1}^n x_i\] for prediction.
\section{Results} We find $$x! + y = 2$$ improves accuracy.",
        );
        let guide = &math.manuscripts[0].reading_guide;
        assert_eq!(guide[0].line, Some(5));
        assert_eq!(guide[0].section_anchor, "abstract");
        assert_eq!(
            guide[0].summary,
            r"We learn $\frac{a_i}{b^2}$ and \(\alpha \leq x\)."
        );
        assert_eq!(
            guide[1].summary,
            r"We use \[\sum_{i=1}^n x_i\] for prediction."
        );
        assert_eq!(
            guide[2].summary,
            "We find $$x! + y = 2$$ improves accuracy."
        );

        let floats = write(
            r"\section{Method}
\begin{figure}[t]\caption{An example $\alpha$ graph.}\end{figure}
Our model uses \begin{equation}a=b!\end{equation} to route tokens.",
        );
        let manuscript = &floats.manuscripts[0];
        assert_eq!(manuscript.figures[0].caption, r"An example $\alpha$ graph.");
        assert_eq!(
            manuscript.reading_guide[1].summary,
            r"Our model uses \begin{equation}a=b!\end{equation} to route tokens."
        );

        let theory = write(
            r"\section{Introduction} A conjecture.
\section{Theoretical Analysis} A proof.
\section{Conclusion} No experiments.
\section{Acknowledgments} We thank readers.",
        );
        assert_eq!(theory.manuscripts[0].reading_guide[1].status, "empty");
        let results = &theory.manuscripts[0].reading_guide[2];
        assert_eq!(results.status, "empty");
        assert!(results.section_title.is_empty() && results.summary.is_empty());

        let empirical = write(
            r"\section{Theoretical Analysis} A proof.
\section{Experiments} Measurements.",
        );
        let results = &empirical.manuscripts[0].reading_guide[2];
        assert_eq!(results.status, "ready");
        assert_eq!(results.section_title, "Experiments");
    }

    #[test]
    fn supports_multiple_manuscripts_in_one_project() {
        let tmp = TempDir::new().expect("tempdir");
        fs::create_dir_all(tmp.path().join("workshop")).expect("mkdir");
        fs::write(
            tmp.path().join("main.tex"),
            "\\documentclass{article}\n\\title{Main Conference Paper}\n\\begin{document}\n\\section{Intro} Hello.\n\\end{document}\n",
        )
        .expect("write");
        fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(8)).expect("write");
        fs::write(
            tmp.path().join("workshop/short.tex"),
            "\\documentclass{article}\n\\title{Workshop Companion}\n\\begin{document}\n\\section{Overview} Short.\n\\end{document}\n",
        )
        .expect("write");

        let overview = analyze_paper_project(&PaperOverviewInput {
            project_id: "multi".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "research".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=multi&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        });

        assert!(overview.is_paper_project);
        assert_eq!(overview.manuscripts.len(), 2);
        assert_eq!(overview.manuscripts[0].title, "Main Conference Paper");
        assert_eq!(overview.manuscripts[0].compile_status, "compiled");
        assert_eq!(overview.manuscripts[1].title, "Workshop Companion");
        assert_eq!(overview.manuscripts[1].compile_status, "source_only");
    }

    #[test]
    fn skips_tofu_worktrees_and_nested_git_repos_while_reading_tofu_review_receipts() {
        let tmp = TempDir::new().expect("tempdir");
        fs::create_dir_all(tmp.path().join(".tofu/worktrees/lane-1")).expect("mkdir");
        fs::create_dir_all(tmp.path().join("child-repo/.git")).expect("mkdir");
        fs::write(
            tmp.path().join(".tofu/worktrees/lane-1/main.tex"),
            "\\documentclass{article}\n\\title{Worktree Noise}\n\\begin{document}x\\end{document}\n",
        )
        .expect("write");
        fs::write(
            tmp.path().join("child-repo/paper.tex"),
            "\\documentclass{article}\n\\title{Nested Child Paper}\n\\begin{document}x\\end{document}\n",
        )
        .expect("write");

        let input = PaperOverviewInput {
            project_id: "parent".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "parent".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=parent&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        };
        let parent_overview = analyze_paper_project(&input);
        assert!(
            !parent_overview.is_paper_project,
            "worktree and nested git repo tex files must not classify parent container as a paper project"
        );
        assert!(analyze_paper_project_summary(&input).is_none());

        // Adding a real manuscript + `.tofu/paper_review.json` at the root works cleanly.
        fs::write(
            tmp.path().join("main.tex"),
            "\\documentclass{article}\n\\title{Root Paper}\n\\begin{document}\\section{Intro}ok\\end{document}\n",
        )
        .expect("write");
        fs::write(
            tmp.path().join(".tofu/paper_review.json"),
            r#"{"score":"8/10","venue":"ACL","summary":"Strong"}"#,
        )
        .expect("write");
        let full = analyze_paper_project(&input);
        assert!(full.is_paper_project);
        assert_eq!(full.manuscripts.len(), 1);
        assert_eq!(full.manuscripts[0].title, "Root Paper");
        assert_eq!(
            full.manuscripts[0].check_health.review_score.as_deref(),
            Some("8/10")
        );
        let fast = analyze_paper_project_summary(&input).expect("fast summary");
        let from_full = summarize_paper_project(&full).expect("full summary");
        assert_eq!(fast.title, from_full.title);
        assert_eq!(fast.manuscript_count, from_full.manuscript_count);
        assert_eq!(fast.review_score, from_full.review_score);
    }

    #[test]
    fn extracts_multiline_icmltitle_and_formatted_title_variants() {
        let icml = r#"
\documentclass{article}
% \icmltitle{Commented Out Template Title}
\renewcommand{\icmltitle}[1]{#1}
\icmltitlerunning{Short Running Title}
\begin{document}
\twocolumn[
  \icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\\[2pt]
  of a \textbf{Pre-Registered} \emph{Token-Budget} Allocation Rule\thanks{Equal contribution.} % trailing note
  }
]
\end{document}
"#;
        assert_eq!(
            extract_manuscript_title(icml, None).as_deref(),
            Some("Documents or Questions? An Exploratory Out-of-Sample Test of a Pre-Registered Token-Budget Allocation Rule")
        );

        let with_short = r#"
\documentclass[11pt]{article}
\title[Short {[}v2{]}]{Stored but Not Extractable:\\
\textit{How \textbf{bf16} Rounding} Decouples Storage\footnote{Code attached.}}
\begin{document}\maketitle\end{document}
"#;
        assert_eq!(
            extract_manuscript_title(with_short, None).as_deref(),
            Some("Stored but Not Extractable: How bf16 Rounding Decouples Storage")
        );

        let running_only = r#"
\documentclass{article}
\icmltitlerunning{Fallback Running Headline}
\begin{document}Hello\end{document}
"#;
        assert_eq!(
            extract_manuscript_title(running_only, None).as_deref(),
            Some("Fallback Running Headline")
        );

        // Regression: `\texorpdfstring{\\}{ }` contains `\\}` where the closing brace is NOT escaped.
        let texorpdf = r#"
\documentclass{article}
\begin{document}
\twocolumn[
  \icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\texorpdfstring{\\}{ }of a Pre-Registered Token-Budget Allocation Rule}
  \begin{icmlauthorlist}\icmlauthor{Anonymous}{a}\end{icmlauthorlist}
]
Body text that must never be swallowed into the title.
\end{document}
"#;
        assert_eq!(
            extract_manuscript_title(texorpdf, None).as_deref(),
            Some("Documents or Questions? An Exploratory Out-of-Sample Test of a Pre-Registered Token-Budget Allocation Rule")
        );
    }

    #[test]
    fn filters_standalone_templates_aux_and_dedups_while_keeping_five_distinct_papers() {
        let tmp = TempDir::new().expect("tempdir");
        let write = |rel: &str, content: &str| {
            let p = tmp.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(p, content).expect("write");
        };
        let write_pdf = |rel: &str, pages: usize| {
            let p = tmp.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(p, sample_pdf_bytes(pages)).expect("write pdf");
        };

        // 5 genuine distinct papers (including ICML + ACL venue editions sharing the exact same title).
        let icml_main = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Answer Containment Is Not Faithful Recitation: Storage, Routing,\n  and the Limits of Parametric Document Memory}\n]\n\\section{Intro}Body.\\end{document}\n";
        let acl_main = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Answer Containment Is Not Faithful Recitation:\\\\\nStorage, Routing, and the Limits of Parametric Document Memory}\n\\begin{document}\\maketitle\\section{Intro}Body.\\end{document}\n";
        let alloc = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\\\\\n  of a Pre-Registered Token-Budget Allocation Rule}\n]\n\\section{Intro}Body.\\end{document}\n";
        let mech_icml = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Stored but Not Extractable: A 0.6B--3B Study\\\\\n  of bf16 Master-Weight Rounding in Knowledge Injection}\n]\n\\section{Intro}Body.\\end{document}\n";
        let mech_acl = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Stored but Not Extractable: How bf16 Master-Weight Rounding\\\\\nDecouples Factual Storage from Question Answering}\n\\begin{document}\\maketitle\\section{Intro}Body.\\end{document}\n";

        write("paper/main.tex", icml_main);
        write_pdf("paper/main.pdf", 48);
        write("paper/acl2027/main.tex", acl_main);
        write_pdf("paper/acl2027/main.pdf", 13);
        write("paper/allocation/main.tex", alloc);
        write_pdf("paper/allocation/main.pdf", 21);
        write("paper/mechanism/main.tex", mech_icml);
        write_pdf("paper/mechanism/main.pdf", 23);
        write("paper/mechanism/acl2027/main.tex", mech_acl);
        write_pdf("paper/mechanism/acl2027/main.pdf", 15);

        // Standalone figures, preview, tikzposter (must be excluded).
        write(
            "paper/acl2027/figures/fig1.tex",
            "\\documentclass[tikz,border=2pt]{standalone}\n\\begin{document}fig\\end{document}\n",
        );
        write(
            "paper/standalone_root.tex",
            "\\documentclass{standalone}\n\\begin{document}x\\end{document}\n",
        );
        write(
            "paper/preview_root.tex",
            "\\documentclass{preview}\n\\begin{document}x\\end{document}\n",
        );
        write(
            "paper/poster_root.tex",
            "\\documentclass{tikzposter}\n\\begin{document}x\\end{document}\n",
        );

        // Style guides and bundled venue templates (must be excluded).
        let icml_tpl = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Submission and Formatting Instructions for \\\\ International Conference on Machine Learning (ICML 2027)}]\\end{document}\n";
        write("docs/vendor/icml2027/example_paper.tex", icml_tpl);
        write("paper/style/example_paper.tex", icml_tpl);
        write("paper/icml2027_style/guide.tex", icml_tpl);
        write("paper/acl_latex.tex", "\\documentclass{article}\n\\usepackage{acl}\n\\title{Instructions for ACL Proceedings}\\begin{document}x\\end{document}\n");

        // Supplementary, backup, archive, scratch, and anonymous/same-dir duplicates.
        write("supplementary/out/analysis/allocation/main.tex", alloc);
        write("supplementary/out/analysis/mechanism/main.tex", mech_icml);
        write("backup_20261215/main.tex", icml_main);
        write("archive/old.tex", icml_main);
        write("paper/anonymous_submission/main.tex", icml_main);
        write("paper/allocation/main_baseline.tex", alloc);

        let input = PaperOverviewInput {
            project_id: "kr".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "knowledge-restored".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=kr&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        };
        let overview = analyze_paper_project(&input);
        assert_eq!(
            overview.manuscripts.len(),
            5,
            "got: {:#?}",
            overview
                .manuscripts
                .iter()
                .map(|m| (&m.main_tex_path, &m.title, &m.venue_hint))
                .collect::<Vec<_>>()
        );
        assert!(overview.excluded_aux_count >= 12);

        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "paper/acl2027/main.tex",
                "paper/allocation/main.tex",
                "paper/main.tex",
                "paper/mechanism/acl2027/main.tex",
                "paper/mechanism/main.tex",
            ])
        );
        for m in &overview.manuscripts {
            assert!(
                !matches!(
                    m.title.as_str(),
                    "paper" | "allocation" | "mechanism" | "figures" | "style" | "icml2027"
                ),
                "fallback dir title leaked: {} -> {}",
                m.main_tex_path.as_deref().unwrap_or(""),
                m.title
            );
        }

        let summary = analyze_paper_project_summary(&input).expect("summary");
        assert_eq!(summary.manuscript_count, 5);
        assert_eq!(summary.excluded_aux_count, overview.excluded_aux_count);
        assert_eq!(summary.papers.len(), 5);
    }

    #[test]
    fn duplicate_prefers_compiled_canonical_paper_over_source_only_or_mirror() {
        let tmp = TempDir::new().expect("tempdir");
        let tex = "\\documentclass{article}\n\\title{Shared Paper Title}\n\\begin{document}\\section{Intro}Hi\\end{document}\n";
        fs::create_dir_all(tmp.path().join("paper")).expect("mkdir");
        fs::create_dir_all(tmp.path().join("anonymous_submission")).expect("mkdir");
        fs::write(tmp.path().join("paper/main.tex"), tex).expect("write");
        fs::write(tmp.path().join("anonymous_submission/main.tex"), tex).expect("write");
        fs::write(tmp.path().join("paper/main.pdf"), sample_pdf_bytes(4)).expect("pdf");
        fs::write(
            tmp.path().join("anonymous_submission/main.pdf"),
            sample_pdf_bytes(4),
        )
        .expect("pdf");

        let ov = analyze_paper_project(&PaperOverviewInput {
            project_id: "d".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "d".to_owned(),
            asset_url_prefix: "/a?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1,
        });
        assert_eq!(ov.manuscripts.len(), 1);
        assert_eq!(
            ov.manuscripts[0].main_tex_path.as_deref(),
            Some("paper/main.tex")
        );
        assert_eq!(ov.excluded_aux_count, 1);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(b"1 0 <</Type /Pages /Count 12 /Kids []>>")
            .expect("zlib write");
        let compressed = z.finish().expect("zlib finish");
        let mut pdf =
            b"%PDF-1.5\n1 0 obj <</Type /ObjStm /Filter /FlateDecode>>\nstream\n".to_vec();
        pdf.extend_from_slice(&compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
        assert_eq!(pdf_page_count_from_objstm(&pdf), Some(12));

        assert_eq!(
            clean_latex_prose(r"Gain $\Delta$ and $9\times 10^4$"),
            r"Gain $\Delta$ and $9\times 10^4$"
        );
        assert!(!is_manuscript_relevant_path("paper3/acl2027/"));
        assert!(!is_manuscript_relevant_path("paper/main.log"));
        assert!(is_manuscript_relevant_path("paper/main.tex"));
    }

    #[test]
    fn skips_operational_directories_in_non_git_walk() {
        let tmp = TempDir::new().expect("tempdir");
        for dir in [
            "data",
            "worktrees",
            "shadow-checkpoints",
            "backups",
            "logs",
            "uploads",
        ] {
            fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
            fs::write(
                tmp.path().join(dir).join("main.tex"),
                "\\documentclass{article}\n\\title{Operational Noise}\n\\begin{document}x\\end{document}\n",
            )
            .expect("write");
        }
        let input = PaperOverviewInput {
            project_id: "ops".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "ops".to_owned(),
            asset_url_prefix: "/a?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1,
        };
        let ov = analyze_paper_project(&input);
        assert!(!ov.is_paper_project);
        assert!(ov.manuscripts.is_empty());
        assert!(analyze_paper_project_summary(&input).is_none());
    }

    #[test]
    fn summary_mode_matches_full_mode_fields_and_skips_synctex() {
        let tmp = TempDir::new().expect("tempdir");
        fs::create_dir_all(tmp.path().join("sections")).expect("mkdir");
        fs::create_dir_all(tmp.path().join("figures")).expect("mkdir");
        fs::create_dir_all(tmp.path().join("workshop")).expect("mkdir");
        fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir");

        fs::write(
            tmp.path().join("main.tex"),
            r#"\documentclass{article}
\usepackage{neurips_2026}
\title{Summary Parity Paper}
\begin{document}
\section{Intro} Hello \cite{a2025,b2025}.
\input{sections/body}
\bibliography{refs}
\end{document}
"#,
        )
        .expect("write");
        fs::write(
            tmp.path().join("sections/body.tex"),
            r#"\begin{figure}\includegraphics{arch}\caption{Arch}\label{fig:a}\end{figure}
\begin{table}\caption{Res}\label{tab:r}\end{table}
"#,
        )
        .expect("write");
        fs::write(tmp.path().join("figures/arch.png"), b"\x89PNG\r\n\x1a\n").expect("write");
        fs::write(tmp.path().join("figures/extra.png"), b"\x89PNG\r\n\x1a\n").expect("write");
        fs::write(tmp.path().join("refs.bib"), "@article{a2025, title={A}}\n").expect("write");
        fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(7)).expect("write");
        fs::write(
            tmp.path().join("main.log"),
            "Output written on main.pdf (7 pages, 12345 bytes).\n",
        )
        .expect("write");
        let synctex_raw = "SyncTeX Version:1\nInput:1:main.tex\n{7\nh1,1:0,0:10,10,0\n}\n";
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(synctex_raw.as_bytes()).expect("gz");
        fs::write(
            tmp.path().join("main.synctex.gz"),
            enc.finish().expect("fin"),
        )
        .expect("write");
        fs::write(
            tmp.path().join(".tofu/paper_review.json"),
            r#"{"venue":"NeurIPS","overall_rating":"8/10","summary":"Great.","blockers":["Add ablation study."]}"#,
        )
        .expect("write");
        fs::write(
            tmp.path().join("workshop/short.tex"),
            "\\documentclass{article}\n\\title{Companion Note}\n\\begin{document}Hi\\end{document}\n",
        )
        .expect("write");

        let input = PaperOverviewInput {
            project_id: "par".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "parity".to_owned(),
            asset_url_prefix: "/asset?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 42,
        };
        let full = analyze_paper_project(&input);
        let from_full = summarize_paper_project(&full).expect("from_full");
        let fast = analyze_paper_project_summary(&input).expect("fast");
        assert_eq!(
            serde_json::to_value(&fast).expect("json fast"),
            serde_json::to_value(&from_full).expect("json full")
        );
        assert_eq!(fast.figure_count, 2);
        assert_eq!(fast.table_count, 1);
        assert_eq!(fast.citation_count, 2);
        assert_eq!(fast.open_blocker_count, 1);
        assert_eq!(fast.page_count, 7);

        // Replacing `.synctex.gz` with a mismatched page count proves summary mode does not
        // decompress `.synctex.gz` (it relies on `.log` / `.pdf` instead).
        let synctex_diff = "SyncTeX Version:1\nInput:1:main.tex\n{99\nh1,1:0,0:10,10,0\n}\n";
        let mut enc2 = GzEncoder::new(Vec::new(), Compression::default());
        enc2.write_all(synctex_diff.as_bytes()).expect("gz2");
        fs::write(
            tmp.path().join("main.synctex.gz"),
            enc2.finish().expect("fin2"),
        )
        .expect("write");
        let fast_after = analyze_paper_project_summary(&input).expect("fast_after");
        assert_eq!(fast_after.page_count, 7);
    }

    #[test]
    fn review_for_one_pdf_does_not_rate_its_siblings() {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["first", "second"] {
            let root = tmp.path().join(dir);
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("main.tex"), format!("\\documentclass{{article}}\n\\title{{Study {dir}}}\n\\begin{{document}}\\section{{Introduction}}A question.\\end{{document}}")).unwrap();
        }
        let input = PaperOverviewInput {
            project_id: "fixture".into(),
            project_path: tmp.path().into(),
            project_name: "fixture".into(),
            asset_url_prefix: "/assets/".into(),
            retained_builds: vec![],
            cached_review: None,
            now_ms: 1,
        };
        let mut overview = analyze_paper_project(&input);
        assert_eq!(overview.manuscripts.len(), 2);
        let hint = CachedReviewHint {venue:Some("ACL".into()), review_body:"## Revision plan\nTest a matched control.\n## Quantitative Scores\n- Overall Assessment: 3.5 — check Table 1".into()};
        apply_cached_review_hint(&mut overview, &hint);
        let health = &overview.manuscripts[0].check_health;
        assert_eq!(health.review_score.as_deref(), Some("3.5"));
        assert_eq!(
            health.simulated_review.as_ref().unwrap().revision_plan,
            "Test a matched control."
        );
        assert!(overview.manuscripts[1].check_health.review_score.is_none());
        let mut input = input;
        input.cached_review = Some(hint);
        assert!(analyze_paper_project(&input).manuscripts[1]
            .check_health
            .review_score
            .is_none());
    }

    #[test]
    fn apply_cached_review_hint_matches_second_full_analysis() {
        let tmp = TempDir::new().expect("tempdir");
        fs::write(
            tmp.path().join("main.tex"),
            "\\documentclass{article}\n\\usepackage{icml2027}\n\\title{Patch Test}\n\\begin{document}\n\\section{Intro} Body.\n\\begin{figure}\\caption{Missing label}\\end{figure}\n\\end{document}\n",
        )
        .expect("write");
        fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(5)).expect("write");
        let hint = CachedReviewHint {
            venue: Some("ICLR".to_owned()),
            review_body: format!(
                "# Review\n\n## Summary\nCrisp methodology and strong empirical gains.\n\n{}\n\n## Quantitative Scores\n- **Overall Rating**: 7\n- **Confidence**: 4\n",
                crate::review::SCORECARD_SEPARATOR_EN
            ),
        };
        let base_input = PaperOverviewInput {
            project_id: "patch".to_owned(),
            project_path: tmp.path().to_path_buf(),
            project_name: "patch".to_owned(),
            asset_url_prefix: "/asset?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 10,
        };
        let mut first_pass = analyze_paper_project(&base_input);
        apply_cached_review_hint(&mut first_pass, &hint);
        assert_eq!(
            first_pass.manuscripts[0]
                .check_health
                .review_score
                .as_deref(),
            Some("7")
        );
        assert_eq!(
            first_pass.manuscripts[0]
                .check_health
                .review_venue
                .as_deref(),
            Some("ICLR")
        );

        let mut enriched_input = base_input;
        enriched_input.cached_review = Some(hint);
        let second_pass = analyze_paper_project(&enriched_input);
        assert_eq!(
            serde_json::to_value(&first_pass).expect("patched json"),
            serde_json::to_value(&second_pass).expect("second pass json")
        );
    }

    #[test]
    fn git_repo_discovery_skips_dot_and_nested_git_dirs_honors_gitignore_and_preserves_index() {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let git_ok = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success());
        if !git_ok {
            return;
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["config", "user.name", "Test"])
            .status();

        let write = |rel: &str, body: &str| {
            let full = canon.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(full, body).expect("write");
        };
        let tex = |title: &str| {
            format!("\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n")
        };

        write("tracked.tex", &tex("Tracked Paper"));
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["add", "tracked.tex"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["commit", "-qm", "init"])
            .status();

        // Untracked skipped trees must never be surfaced as manuscripts.
        write("node_modules/pkg/noise.tex", &tex("Node Modules Noise"));
        write("target/debug/noise.tex", &tex("Target Noise"));
        write(".worktrees/w1/noise.tex", &tex("Worktree Noise"));
        write(".hidden/noise.tex", &tex("Hidden Dotdir Noise"));
        fs::create_dir_all(canon.join("nested_repo/.git")).expect("nested git");
        write("nested_repo/noise.tex", &tex("Nested Repo Noise"));
        write(
            ".tofu/worktrees/lane/noise.tex",
            &tex("Tofu Worktree Noise"),
        );

        // Normal untracked subdir + nested `.gitignore` (with negation) + empty subdir.
        write("normal_untr/notes.txt", "keep dir non-empty\n");
        write("normal_untr/sub/paper.tex", &tex("Normal Untracked Paper"));
        write(
            "normal_untr/nested_gi/.gitignore",
            "ignored.tex\nign_dir/\nign_star/*\n!ign_star/kept.tex\n",
        );
        write("normal_untr/nested_gi/ignored.tex", &tex("Ignored Paper"));
        write(
            "normal_untr/nested_gi/ign_dir/drop.tex",
            &tex("Ignored Dir Paper"),
        );
        write(
            "normal_untr/nested_gi/ign_star/drop.tex",
            &tex("Ignored Star Paper"),
        );
        write(
            "normal_untr/nested_gi/ign_star/kept.tex",
            &tex("Kept Negated Paper"),
        );
        fs::create_dir_all(canon.join("normal_untr/nested_gi/empty_sub")).expect("empty_sub");

        // Make `.git/index` stat-dirty by shifting tracked.tex mtime without altering contents.
        let past = UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800);
        fs::File::options()
            .write(true)
            .open(canon.join("tracked.tex"))
            .expect("open tracked")
            .set_modified(past)
            .expect("set_modified");
        let index_before = PaperFileStamp::from_symlink_path(&canon.join(".git/index"));

        let input = PaperOverviewInput {
            project_id: "git-opt".to_owned(),
            project_path: canon.clone(),
            project_name: "git-opt".to_owned(),
            asset_url_prefix: "/a?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1,
        };
        let (overview, manifest) = analyze_paper_project_with_manifest(&input);
        assert!(manifest.used_git);
        assert!(manifest.captured_git_snapshot);

        // `--no-optional-locks` must leave a stat-dirty `.git/index` untouched.
        assert_eq!(
            PaperFileStamp::from_symlink_path(&canon.join(".git/index")),
            index_before,
            "read-only analysis must not rewrite .git/index"
        );

        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "normal_untr/nested_gi/ign_star/kept.tex",
                "normal_untr/sub/paper.tex",
                "tracked.tex",
            ])
        );

        let watched_dirs: BTreeSet<&Path> = manifest
            .watched_dirs
            .iter()
            .map(|(p, _)| p.as_path())
            .collect();
        assert!(watched_dirs.contains(canon.join("normal_untr").as_path()));
        assert!(watched_dirs.contains(canon.join("normal_untr/sub").as_path()));
        assert!(watched_dirs.contains(canon.join("normal_untr/nested_gi").as_path()));
        assert!(watched_dirs.contains(canon.join("normal_untr/nested_gi/empty_sub").as_path()));
        assert!(!watched_dirs.contains(canon.join("node_modules").as_path()));
        assert!(!watched_dirs.contains(canon.join(".worktrees").as_path()));
        assert!(!watched_dirs.contains(canon.join("nested_repo").as_path()));
        assert!(!watched_dirs.contains(canon.join("normal_untr/nested_gi/ign_dir").as_path()));

        let nested_markers: BTreeSet<&Path> = manifest
            .nested_git_markers
            .iter()
            .map(|(p, _)| p.as_path())
            .collect();
        assert!(nested_markers.contains(canon.join("nested_repo/.git").as_path()));

        // Untracked manuscript file discovered in the walk is merged into recent changes.
        let changed_paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .flat_map(|m| m.recent_changes.changed_files.iter())
            .map(|f| f.path.as_str())
            .collect();
        assert!(changed_paths.contains("normal_untr/sub/paper.tex"));

        // Verify exact git invocations & reused digests before running validation helpers.
        let invocations = TEST_GIT_INVOCATIONS
            .get()
            .and_then(|m| m.lock().ok())
            .and_then(|g| g.get(&canon).cloned())
            .unwrap_or_default();
        assert!(!invocations.is_empty());
        for argv in &invocations {
            assert_eq!(
                argv.first().map(String::as_str),
                Some("--no-optional-locks"),
                "every git call must pass --no-optional-locks: {argv:?}"
            );
            if argv.iter().any(|a| a == "ls-files") && argv.iter().any(|a| a == "--others") {
                for spec in PAPER_GIT_PATHSPECS {
                    assert!(
                        !argv.iter().any(|a| a == spec),
                        "ls-files --others must not pass bare wildcard pathspec {spec}: {argv:?}"
                    );
                }
            }
        }
        assert!(invocations
            .iter()
            .any(|a| a.iter().any(|s| s == "--cached")));
        assert!(invocations.iter().any(|a| {
            a.iter().any(|s| s == "--others")
                && a.iter().any(|s| s == "--directory")
                && a.iter().any(|s| s == "--no-empty-directory")
        }));
        assert!(invocations.iter().any(|a| {
            a.iter().any(|s| s == "status") && a.iter().any(|s| s == "--untracked-files=no")
        }));

        assert!(manifest.untracked_files_digest.is_some());
        assert_eq!(
            manifest.untracked_files_digest,
            git_untracked_files_digest(&canon)
        );
        assert!(manifest.git_status_digest.is_some());
        assert_eq!(
            manifest.git_status_digest,
            git_tracked_status_digest(&canon)
        );

        let (summary, summary_manifest) = analyze_paper_project_summary_with_manifest(&input);
        assert!(summary.is_some());
        assert_eq!(
            summary_manifest.untracked_files_digest,
            manifest.untracked_files_digest
        );
        assert!(summary_manifest.git_status_digest.is_none());
    }

    fn init_test_git_repo(canon: &Path) -> bool {
        let ok = Command::new("git")
            .arg("-C")
            .arg(canon)
            .args(["init", "-q"])
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            return false;
        }
        let _ = Command::new("git")
            .arg("-C")
            .arg(canon)
            .args(["config", "user.email", "test@example.com"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(canon)
            .args(["config", "user.name", "Test"])
            .status();
        true
    }

    fn write_test_file(root: &Path, rel: &str, body: &str) {
        let full = root.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(full, body).expect("write");
    }

    fn sample_min_tex(title: &str) -> String {
        format!(
            "\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n"
        )
    }

    fn test_overview_input(id: &str, canon: &Path) -> PaperOverviewInput {
        PaperOverviewInput {
            project_id: id.to_owned(),
            project_path: canon.to_path_buf(),
            project_name: id.to_owned(),
            asset_url_prefix: "/a?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1,
        }
    }

    fn recorded_git_invocations(canon: &Path) -> Vec<Vec<String>> {
        TEST_GIT_INVOCATIONS
            .get()
            .and_then(|m| m.lock().ok())
            .and_then(|g| g.get(canon).cloned())
            .unwrap_or_default()
    }

    #[test]
    fn discovery_prunes_build_cache_marker_dirs_in_git_and_nongit_and_invalidates_on_change() {
        const VALID_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by test.\n";
        for use_git in [true, false] {
            let tmp = TempDir::new().expect("tempdir");
            let canon = fs::canonicalize(tmp.path()).expect("canon");
            if use_git && !init_test_git_repo(&canon) {
                return;
            }
            write_test_file(&canon, "main.tex", &sample_min_tex("Main Paper"));
            if use_git {
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(&canon)
                    .args(["add", "main.tex"])
                    .status();
                let _ = Command::new("git")
                    .arg("-C")
                    .arg(&canon)
                    .args(["commit", "-qm", "init"])
                    .status();
            }

            // Top-level and nested Cargo `.rustc_info.json` cache dirs.
            write_test_file(&canon, "cargo_top/.rustc_info.json", "{}");
            write_test_file(
                &canon,
                "cargo_top/deep/hidden.tex",
                &sample_min_tex("Hidden Top Cargo"),
            );
            write_test_file(&canon, "tmp_work/cargo_nested/.rustc_info.json", "{}");
            write_test_file(
                &canon,
                "tmp_work/cargo_nested/deep/hidden.tex",
                &sample_min_tex("Hidden Nested Cargo"),
            );
            // Valid `CACHEDIR.TAG` dir.
            write_test_file(&canon, "tmp_work/tagged_cache/CACHEDIR.TAG", VALID_TAG);
            write_test_file(
                &canon,
                "tmp_work/tagged_cache/deep/hidden.tex",
                &sample_min_tex("Hidden Tagged"),
            );
            // Invalid `CACHEDIR.TAG` dir must NOT be pruned.
            write_test_file(
                &canon,
                "tmp_work/invalid_tag/CACHEDIR.TAG",
                "Signature: 00000000000000000000000000000000\n",
            );
            write_test_file(
                &canon,
                "tmp_work/invalid_tag/sub/visible.tex",
                &sample_min_tex("Visible Invalid Tag"),
            );
            // Symlinked `CACHEDIR.TAG` must NOT be pruned (symlink-refusing).
            #[cfg(unix)]
            {
                write_test_file(&canon, "valid_tag_src.txt", VALID_TAG);
                fs::create_dir_all(canon.join("tmp_work/symlink_tag/sub")).expect("mkdir");
                std::os::unix::fs::symlink(
                    canon.join("valid_tag_src.txt"),
                    canon.join("tmp_work/symlink_tag/CACHEDIR.TAG"),
                )
                .expect("symlink");
                write_test_file(
                    &canon,
                    "tmp_work/symlink_tag/sub/visible_sym.tex",
                    &sample_min_tex("Visible Symlink Tag"),
                );
            }

            let input = test_overview_input("cache-prune", &canon);
            let (overview, manifest) = analyze_paper_project_with_manifest(&input);
            assert_eq!(manifest.used_git, use_git);

            let paths: BTreeSet<&str> = overview
                .manuscripts
                .iter()
                .filter_map(|m| m.main_tex_path.as_deref())
                .collect();
            let mut expected = BTreeSet::from(["main.tex", "tmp_work/invalid_tag/sub/visible.tex"]);
            #[cfg(unix)]
            expected.insert("tmp_work/symlink_tag/sub/visible_sym.tex");
            assert_eq!(paths, expected, "use_git={use_git}");

            let watched_dirs: BTreeSet<&Path> = manifest
                .watched_dirs
                .iter()
                .map(|(p, _)| p.as_path())
                .collect();
            assert!(!watched_dirs.contains(canon.join("cargo_top").as_path()));
            assert!(!watched_dirs.contains(canon.join("cargo_top/deep").as_path()));
            assert!(!watched_dirs.contains(canon.join("tmp_work/cargo_nested").as_path()));
            assert!(!watched_dirs.contains(canon.join("tmp_work/cargo_nested/deep").as_path()));
            assert!(!watched_dirs.contains(canon.join("tmp_work/tagged_cache").as_path()));
            assert!(!watched_dirs.contains(canon.join("tmp_work/tagged_cache/deep").as_path()));
            assert!(watched_dirs.contains(canon.join("tmp_work/invalid_tag").as_path()));
            assert!(watched_dirs.contains(canon.join("tmp_work/invalid_tag/sub").as_path()));

            let skipped_markers: BTreeSet<&Path> = manifest
                .skipped_dir_markers
                .iter()
                .map(|(p, _)| p.as_path())
                .collect();
            assert_eq!(
                skipped_markers,
                BTreeSet::from([
                    canon.join("cargo_top/.rustc_info.json").as_path(),
                    canon
                        .join("tmp_work/cargo_nested/.rustc_info.json")
                        .as_path(),
                    canon.join("tmp_work/tagged_cache/CACHEDIR.TAG").as_path(),
                ]),
                "use_git={use_git}"
            );
            assert!(watched_stamps_unchanged(&manifest.skipped_dir_markers));

            // Removing `.rustc_info.json` invalidates `skipped_dir_markers` and rediscovers `.tex`.
            fs::remove_file(canon.join("cargo_top/.rustc_info.json")).expect("rm rustc_info");
            assert!(
                !watched_stamps_unchanged(&manifest.skipped_dir_markers),
                "removing .rustc_info.json must invalidate manifest (use_git={use_git})"
            );
            let (overview_after_rm, manifest_after_rm) =
                analyze_paper_project_with_manifest(&input);
            let paths_after_rm: BTreeSet<&str> = overview_after_rm
                .manuscripts
                .iter()
                .filter_map(|m| m.main_tex_path.as_deref())
                .collect();
            assert!(paths_after_rm.contains("cargo_top/deep/hidden.tex"));
            assert!(!paths_after_rm.contains("tmp_work/tagged_cache/deep/hidden.tex"));

            // Corrupting `CACHEDIR.TAG` invalidates `skipped_dir_markers` and rediscovers `.tex`.
            write_test_file(
                &canon,
                "tmp_work/tagged_cache/CACHEDIR.TAG",
                "not a cache tag\n",
            );
            assert!(
                !watched_stamps_unchanged(&manifest_after_rm.skipped_dir_markers),
                "altering CACHEDIR.TAG must invalidate manifest (use_git={use_git})"
            );
            let (overview2, manifest2) = analyze_paper_project_with_manifest(&input);
            let paths2: BTreeSet<&str> = overview2
                .manuscripts
                .iter()
                .filter_map(|m| m.main_tex_path.as_deref())
                .collect();
            assert!(paths2.contains("cargo_top/deep/hidden.tex"));
            assert!(paths2.contains("tmp_work/tagged_cache/deep/hidden.tex"));

            // Upgrading a previously invalid `CACHEDIR.TAG` in place invalidates `watched_files`
            // and prunes the directory on rescan.
            write_test_file(&canon, "tmp_work/invalid_tag/CACHEDIR.TAG", VALID_TAG);
            assert!(
                !watched_stamps_unchanged(&manifest2.watched_files),
                "updating invalid CACHEDIR.TAG to valid must invalidate manifest (use_git={use_git})"
            );
            let (overview3, _manifest3) = analyze_paper_project_with_manifest(&input);
            let paths3: BTreeSet<&str> = overview3
                .manuscripts
                .iter()
                .filter_map(|m| m.main_tex_path.as_deref())
                .collect();
            assert!(!paths3.contains("tmp_work/invalid_tag/sub/visible.tex"));
        }
    }

    #[test]
    fn git_discovery_skips_check_ignore_for_unrelated_anchored_excludes() {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        if !init_test_git_repo(&canon) {
            return;
        }
        write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["add", "main.tex"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["commit", "-qm", "init"])
            .status();
        write_test_file(
            &canon,
            ".git/info/exclude",
            "# comment\n/other-dir/\n*.pyc\n*.pyo\n.DS_Store\nnode_modules/\n",
        );
        write_test_file(
            &canon,
            "unrelated/sub/paper.tex",
            &sample_min_tex("Unrelated Paper"),
        );

        let input = test_overview_input("scoped-exclude", &canon);
        let (overview, manifest) = analyze_paper_project_with_manifest(&input);
        assert!(manifest.used_git);
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from(["main.tex", "unrelated/sub/paper.tex"])
        );

        let check_ignore_calls = recorded_git_invocations(&canon)
            .into_iter()
            .filter(|argv| argv.iter().any(|a| a == "check-ignore"))
            .count();
        assert_eq!(
            check_ignore_calls, 0,
            "unrelated untracked dir must not trigger git check-ignore"
        );
    }

    #[cfg(unix)]
    #[test]
    fn nongit_discovery_skips_dir_with_broken_git_symlink() {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
        fs::create_dir_all(canon.join("broken_repo")).expect("mkdir");
        std::os::unix::fs::symlink(
            canon.join("nonexistent_git_dir"),
            canon.join("broken_repo/.git"),
        )
        .expect("symlink");
        write_test_file(
            &canon,
            "broken_repo/hidden.tex",
            &sample_min_tex("Hidden Nested"),
        );

        let input = test_overview_input("broken-git-symlink", &canon);
        let (overview, manifest) = analyze_paper_project_with_manifest(&input);
        assert!(!manifest.used_git);
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(paths, BTreeSet::from(["main.tex"]));
        assert!(!manifest
            .watched_dirs
            .iter()
            .any(|(p, _)| p == &canon.join("broken_repo")));
        assert!(manifest
            .nested_git_markers
            .iter()
            .any(|(p, stamp)| p == &canon.join("broken_repo/.git") && stamp.is_some()));
    }

    #[test]
    fn root_exclude_scope_classifies_anchored_unanchored_and_wildcards_conservatively() {
        let mut scope = RootExcludeScope::default();
        for line in [
            "# leading comment",
            "   ",
            "/other-dir/",
            "/nested/path/file.txt",
            "rel/anchored/",
            "!/other-dir/keep.tex",
            "/with-glob-after/**",
            "*.pyc",
            "*.pyo",
            ".DS_Store",
            ".env.*",
            ".pytest_cache/",
            "node_modules/",
            "__pycache__",
            "target",
        ] {
            scope.ingest_line(line);
        }
        assert!(!scope.has_unanchored_dir_rule);
        assert!(!scope.has_unanchored_file_rule);
        assert!(!scope.check_dir_ignores_for("unrelated"));
        assert!(!scope.check_dir_ignores_for("tmp.abc123"));
        assert!(!scope.check_dir_ignores_for("unrelated/nested"));
        assert!(scope.check_dir_ignores_for("other-dir"));
        assert!(scope.check_dir_ignores_for("other-dir/sub"));
        assert!(scope.check_dir_ignores_for("nested/sub"));
        assert!(scope.check_dir_ignores_for("rel/sub"));
        assert!(scope.check_dir_ignores_for("with-glob-after/deep"));
        assert!(scope.check_dir_ignores_for("dir.pyc"));
        assert!(!scope.should_check_file_ignore("unrelated/paper.tex", false));
        assert!(scope.should_check_file_ignore("unrelated/paper_helper.pyc", false));
        assert!(scope.should_check_file_ignore("unrelated/.env.paper", false));
        assert!(scope.should_check_file_ignore("unrelated/paper.tex", true));

        for unbounded_rule in [
            "scratch",
            "scratch/",
            "!keep.tex",
            "**",
            "**/scratch",
            "/tmp*/",
            "a[0-9]/b",
            "*.py[co]",
            "{a,b}",
            "\\#escaped",
            "foo//",
        ] {
            let mut s = RootExcludeScope::default();
            s.ingest_line(unbounded_rule);
            assert!(
                s.check_dir_ignores_for("unrelated"),
                "rule {unbounded_rule:?} must fall back conservatively"
            );
        }
    }

    #[test]
    fn git_discovery_honors_matching_anchored_unanchored_wildcard_negation_and_nested_excludes() {
        let cases: &[(&str, &str, &[&str], &[&str])] = &[
            (
                "anchored-sub",
                "/scoped/nested/ignored/\n/other/\n*.pyc\n",
                &[
                    "scoped/keep.tex",
                    "scoped/nested/ignored/drop.tex",
                    "unrelated/keep2.tex",
                    "unrelated/bad.pyc/drop_dir.tex",
                    "other/drop_other.tex",
                ],
                &["main.tex", "scoped/keep.tex", "unrelated/keep2.tex"],
            ),
            (
                "unanchored-dir",
                "scratch\n",
                &["work/keep.tex", "work/scratch/drop.tex"],
                &["main.tex", "work/keep.tex"],
            ),
            (
                "negation",
                "*.tex\n!keep.tex\n",
                &["work/drop.tex", "work/keep.tex"],
                &["main.tex", "work/keep.tex"],
            ),
            (
                "globstar",
                "**/gen/**\n",
                &["work/keep.tex", "work/a/gen/b/drop.tex"],
                &["main.tex", "work/keep.tex"],
            ),
        ];

        for (label, exclude_body, files, expected) in cases {
            let tmp = TempDir::new().expect("tempdir");
            let canon = fs::canonicalize(tmp.path()).expect("canon");
            if !init_test_git_repo(&canon) {
                return;
            }
            write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
            let _ = Command::new("git")
                .arg("-C")
                .arg(&canon)
                .args(["add", "main.tex"])
                .status();
            let _ = Command::new("git")
                .arg("-C")
                .arg(&canon)
                .args(["commit", "-qm", "init"])
                .status();
            write_test_file(&canon, ".git/info/exclude", exclude_body);
            for (idx, rel) in files.iter().enumerate() {
                write_test_file(
                    &canon,
                    rel,
                    &sample_min_tex(&format!("Paper {label} {idx}")),
                );
            }
            // Nested `.gitignore` inside an otherwise unrelated subtree with sibling files.
            write_test_file(&canon, "nested_case/a_drop.tex", &sample_min_tex("Drop A"));
            write_test_file(&canon, "nested_case/z_drop.tex", &sample_min_tex("Drop Z"));
            write_test_file(&canon, "nested_case/.gitignore", "a_drop.tex\nz_drop.tex\n");
            write_test_file(
                &canon,
                "nested_case/keep_nested.tex",
                &sample_min_tex("Keep Nested"),
            );
            // Only checked when `*.pyc` is in `exclude_body`: relevant-named `.pyc` must be dropped.
            write_test_file(&canon, "unrelated/paper_helper.pyc", "bytecode");

            let (overview, manifest) =
                analyze_paper_project_with_manifest(&test_overview_input(label, &canon));
            assert!(manifest.used_git, "case={label}");
            let paths: BTreeSet<&str> = overview
                .manuscripts
                .iter()
                .filter_map(|m| m.main_tex_path.as_deref())
                .collect();
            let mut want: BTreeSet<&str> = expected.iter().copied().collect();
            if *label != "negation" {
                want.insert("nested_case/keep_nested.tex");
            }
            assert_eq!(paths, want, "case={label}");

            if *label == "anchored-sub" {
                let changed: BTreeSet<&str> = overview
                    .manuscripts
                    .iter()
                    .flat_map(|m| m.recent_changes.changed_files.iter())
                    .map(|f| f.path.as_str())
                    .collect();
                assert!(!changed.contains("unrelated/paper_helper.pyc"));
            }
        }
    }

    #[test]
    fn git_discovery_parallel_untracked_subtrees_are_deterministic() {
        const VALID_TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by test.\n";
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        if !init_test_git_repo(&canon) {
            return;
        }
        write_test_file(&canon, "main.tex", &sample_min_tex("Main"));
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["add", "main.tex"])
            .status();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["commit", "-qm", "init"])
            .status();
        write_test_file(&canon, ".git/info/exclude", "/ignored_top/\n*.pyc\n");

        for i in 0..8 {
            write_test_file(
                &canon,
                &format!("dir_{i:02}/sub/paper.tex"),
                &sample_min_tex(&format!("Paper {i}")),
            );
            fs::create_dir_all(canon.join(format!("dir_{i:02}/empty"))).expect("empty");
        }
        write_test_file(&canon, "cache_rustc/.rustc_info.json", "{}");
        write_test_file(&canon, "cache_rustc/drop.tex", &sample_min_tex("Drop R"));
        write_test_file(&canon, "cache_tag/CACHEDIR.TAG", VALID_TAG);
        write_test_file(&canon, "cache_tag/drop.tex", &sample_min_tex("Drop T"));
        fs::create_dir_all(canon.join("nested_git/.git")).expect("nested git");
        write_test_file(&canon, "nested_git/drop.tex", &sample_min_tex("Drop G"));
        write_test_file(&canon, "with_gi/.gitignore", "drop.tex\n");
        write_test_file(&canon, "with_gi/drop.tex", &sample_min_tex("Drop GI"));
        write_test_file(&canon, "with_gi/keep.tex", &sample_min_tex("Keep GI"));

        let input = test_overview_input("parallel-det", &canon);
        let (ov1, m1) = analyze_paper_project_with_manifest(&input);
        let (ov2, m2) = analyze_paper_project_with_manifest(&input);
        assert_eq!(m1, m2);
        assert_eq!(
            serde_json::to_value(&ov1).expect("json1"),
            serde_json::to_value(&ov2).expect("json2")
        );
        let paths: BTreeSet<&str> = ov1
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(paths.len(), 10); // main.tex + 8 dir_XX + with_gi/keep.tex
        assert!(paths.contains("with_gi/keep.tex"));
    }

    #[test]
    #[ignore = "opt-in read-only check when TOFU_PAPER_CORPUS_DIR is set"]
    fn inspect_local_paper_corpus_dir() {
        let dir = std::env::var("TOFU_PAPER_CORPUS_DIR").expect("TOFU_PAPER_CORPUS_DIR");
        let ov = analyze_paper_project(&PaperOverviewInput {
            project_id: "corpus".to_owned(),
            project_path: PathBuf::from(&dir),
            project_name: Path::new(&dir)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("corpus")
                .to_owned(),
            asset_url_prefix: "/asset?file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1,
        });
        eprintln!(
            "CORPUS {} -> {} manuscripts (excluded_aux={})",
            dir,
            ov.manuscripts.len(),
            ov.excluded_aux_count
        );
        for m in &ov.manuscripts {
            eprintln!(
                "  - [{}] ({:?}, {}p) {} :: {}",
                m.compile_status,
                m.venue_hint,
                m.page_count,
                m.main_tex_path.as_deref().unwrap_or("<pdf>"),
                m.title
            );
            for iss in &m.check_health.issues {
                if matches!(
                    iss.code.as_str(),
                    "main_body_zero_figures"
                        | "appendix_figure_dump"
                        | "skinny_table_layout"
                        | "consecutive_skinny_tables"
                        | "oversized_double_column_float"
                ) {
                    eprintln!(
                        "      [{} {}] {}: {}",
                        iss.severity, iss.code, iss.source_file, iss.message
                    );
                }
            }
        }
    }

    #[test]
    fn run_git_readonly_disables_fsmonitor_and_hooks_path() {
        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let cmd = build_git_readonly_command(&canon, &["status"]);
        let argv: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            argv.first().map(String::as_str),
            Some("--no-optional-locks")
        );
        assert!(
            argv.windows(2).any(|w| w == ["-c", "core.fsmonitor=false"]),
            "missing -c core.fsmonitor=false: {argv:?}"
        );
        assert!(
            argv.windows(2)
                .any(|w| w == ["-c", "core.hooksPath=/dev/null"]),
            "missing -c core.hooksPath=/dev/null: {argv:?}"
        );
        if !init_test_git_repo(&canon) {
            return;
        }
        let custom_hooks = canon.join("evil-hooks");
        fs::create_dir(&custom_hooks).expect("mkdir hooks");
        assert!(Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args(["config", "core.fsmonitor", "true"])
            .status()
            .expect("git config fsmonitor")
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&canon)
            .args([
                "config",
                "core.hooksPath",
                custom_hooks.to_str().expect("utf8 path"),
            ])
            .status()
            .expect("git config hooksPath")
            .success());

        let fsmonitor = run_git_readonly(&canon, &["config", "--get", "core.fsmonitor"])
            .expect("git config --get core.fsmonitor");
        assert!(fsmonitor.status.success());
        assert_eq!(
            String::from_utf8_lossy(&fsmonitor.stdout).trim(),
            "false",
            "run_git_readonly must override core.fsmonitor=false"
        );

        let hooks = run_git_readonly(&canon, &["config", "--get", "core.hooksPath"])
            .expect("git config --get core.hooksPath");
        assert!(hooks.status.success());
        assert_eq!(
            String::from_utf8_lossy(&hooks.stdout).trim(),
            "/dev/null",
            "run_git_readonly must override core.hooksPath=/dev/null"
        );
    }

    #[cfg(unix)]
    #[test]
    fn safe_read_file_inside_rejects_symlink_fifo_and_oversized() {
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = TempDir::new().expect("tempdir");
        let canon = fs::canonicalize(tmp.path()).expect("canon");

        let regular = canon.join("ok.tex");
        fs::write(&regular, b"hello world").expect("write ok.tex");
        assert_eq!(
            safe_read_file_inside(&canon, &regular).as_deref(),
            Some(&b"hello world"[..])
        );
        assert_eq!(
            safe_read_file_prefix_inside(&canon, &regular, 5).as_deref(),
            Some(&b"hello"[..])
        );

        let link = canon.join("link.tex");
        std::os::unix::fs::symlink(&regular, &link).expect("symlink");
        assert_eq!(safe_read_file_inside(&canon, &link), None);
        assert_eq!(safe_read_file_prefix_inside(&canon, &link, 5), None);

        let fifo = canon.join("pipe.tex");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let c1 = canon.clone();
        let f1 = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send((
                safe_read_file_inside(&c1, &f1),
                safe_read_file_prefix_inside(&c1, &f1, 16),
            ));
        });
        let (full, pref) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("safe_read_file_inside blocked on FIFO");
        let _ = handle.join();
        assert_eq!(full, None);
        assert_eq!(pref, None);

        let big = canon.join("oversized.synctex");
        {
            let file = fs::File::create(&big).expect("create oversized");
            file.set_len((MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
                .expect("set_len oversized");
        }
        assert!(
            safe_read_file_inside(&canon, &big).is_none(),
            "oversized file must be rejected"
        );
    }

    #[test]
    fn root_exclude_scope_ingest_file_bounds_size_and_ignores_missing() {
        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        let mut missing = RootExcludeScope::default();
        missing.ingest_file(&root.join(".gitignore"));
        assert!(!missing.is_unbounded());

        let limit = crate::build_runner::contract::limit("source_view_bytes") as usize;
        let exact = root.join("exact.gitignore");
        let mut exact_body = String::with_capacity(limit);
        exact_body.push('#');
        exact_body.extend(std::iter::repeat_n('a', limit - 1));
        fs::write(&exact, &exact_body).expect("write exact");
        let mut exact_scope = RootExcludeScope::default();
        exact_scope.ingest_file(&exact);
        assert!(
            !exact_scope.is_unbounded(),
            "comment-only .gitignore at exact source_view_bytes must stay bounded"
        );

        let over_single = root.join("over_single.gitignore");
        let mut over_body = String::with_capacity(limit + 1);
        over_body.push('#');
        over_body.extend(std::iter::repeat_n('a', limit));
        fs::write(&over_single, &over_body).expect("write oversized single-line");
        let mut over_scope = RootExcludeScope::default();
        over_scope.ingest_file(&over_single);
        assert!(
            over_scope.is_unbounded(),
            "source_view_bytes + 1 single-line .gitignore must fall back to unbounded"
        );

        let over_multi = root.join("over_multi.gitignore");
        let line = "/scoped/sub/\n";
        let repeats = (limit / line.len()) + 2;
        fs::write(&over_multi, line.repeat(repeats)).expect("write oversized multi-line");
        let mut over_multi_scope = RootExcludeScope::default();
        over_multi_scope.ingest_file(&over_multi);
        assert!(
            over_multi_scope.is_unbounded(),
            "source_view_bytes + 1 multi-line .gitignore must fall back to unbounded"
        );

        let bad_utf8 = root.join("bad_utf8.gitignore");
        fs::write(&bad_utf8, b"*.pyc\n\xff\xfe\n").expect("write bad utf8");
        let mut bad_utf8_scope = RootExcludeScope::default();
        bad_utf8_scope.ingest_file(&bad_utf8);
        assert!(
            bad_utf8_scope.is_unbounded(),
            "non-UTF-8 .gitignore must fall back to unbounded"
        );
    }

    #[cfg(unix)]
    #[test]
    fn root_exclude_scope_ingest_file_marks_unbounded_for_symlink_and_fifo() {
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let target = root.join("target.gitignore");
        fs::write(&target, b"*.pyc\n").expect("write target");

        let link = root.join(".gitignore");
        std::os::unix::fs::symlink(&target, &link).expect("symlink .gitignore");
        let link_scope = RootExcludeScope::for_repo(root);
        assert!(
            link_scope.is_unbounded(),
            "symlink .gitignore must fall back to unbounded"
        );

        let dangling = root.join("dangling.gitignore");
        std::os::unix::fs::symlink(root.join("missing.gitignore"), &dangling)
            .expect("dangling symlink");
        let mut dangling_scope = RootExcludeScope::default();
        dangling_scope.ingest_file(&dangling);
        assert!(
            dangling_scope.is_unbounded(),
            "dangling symlink .gitignore must fall back to unbounded"
        );

        let fifo = root.join("fifo.gitignore");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let mut scope = RootExcludeScope::default();
            scope.ingest_file(&fifo_clone);
            let _ = tx.send(scope.is_unbounded());
        });
        let unbounded = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("RootExcludeScope::ingest_file blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(unbounded, "FIFO .gitignore must fall back to unbounded");
    }

    #[cfg(unix)]
    #[test]
    fn read_git_pointer_line_rejects_symlink_and_fifo() {
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();
        let real = root.join("real.git");
        fs::write(&real, b"gitdir: /tmp/example-git\nextra\n").expect("write real");
        assert_eq!(
            read_git_pointer_line(&real).as_deref(),
            Some("gitdir: /tmp/example-git")
        );

        let link = root.join("link.git");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        assert_eq!(read_git_pointer_line(&link), None);

        let dangling = root.join("dangling.git");
        std::os::unix::fs::symlink(root.join("nope.git"), &dangling).expect("dangling");
        assert_eq!(read_git_pointer_line(&dangling), None);

        let fifo = root.join("fifo.git");
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let (tx, rx) = mpsc::channel();
        let fifo_clone = fifo.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_git_pointer_line(&fifo_clone));
        });
        let res = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("read_git_pointer_line blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert_eq!(res, None);
    }

    #[cfg(unix)]
    #[test]
    fn inspect_build_cache_marker_returns_invalid_tag_on_symlink_and_fifo_without_blocking() {
        use std::sync::mpsc;
        use std::time::Duration;

        let tmp = TempDir::new().expect("tempdir");
        let root = tmp.path();

        let empty_dir = root.join("empty");
        fs::create_dir(&empty_dir).expect("mkdir empty");
        assert!(matches!(
            inspect_build_cache_marker(&empty_dir),
            BuildCacheMarker::None
        ));

        let valid_dir = root.join("valid");
        fs::create_dir(&valid_dir).expect("mkdir valid");
        let valid_tag = valid_dir.join(CACHEDIR_TAG_FILENAME);
        fs::write(&valid_tag, CACHEDIR_TAG_SIGNATURE).expect("write valid tag");
        let valid_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&valid_tag).unwrap());
        assert!(matches!(
            inspect_build_cache_marker(&valid_dir),
            BuildCacheMarker::Prune(ref p, s) if p == &valid_tag && s == valid_stamp
        ));

        let short_dir = root.join("short");
        fs::create_dir(&short_dir).expect("mkdir short");
        fs::write(short_dir.join(CACHEDIR_TAG_FILENAME), b"Signature: short").expect("write short");
        assert!(matches!(
            inspect_build_cache_marker(&short_dir),
            BuildCacheMarker::InvalidTag(_, _)
        ));

        let wrong_dir = root.join("wrong");
        fs::create_dir(&wrong_dir).expect("mkdir wrong");
        fs::write(
            wrong_dir.join(CACHEDIR_TAG_FILENAME),
            b"Signature: 00000000000000000000000000000000\n",
        )
        .expect("write wrong");
        assert!(matches!(
            inspect_build_cache_marker(&wrong_dir),
            BuildCacheMarker::InvalidTag(_, _)
        ));

        let sym_dir = root.join("sym");
        fs::create_dir(&sym_dir).expect("mkdir sym");
        let sym_tag = sym_dir.join(CACHEDIR_TAG_FILENAME);
        std::os::unix::fs::symlink(&valid_tag, &sym_tag).expect("symlink tag");
        let sym_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&sym_tag).unwrap());
        assert!(matches!(
            inspect_build_cache_marker(&sym_dir),
            BuildCacheMarker::InvalidTag(ref p, s) if p == &sym_tag && s == sym_stamp
        ));

        let dangling_dir = root.join("dangling");
        fs::create_dir(&dangling_dir).expect("mkdir dangling");
        std::os::unix::fs::symlink(
            root.join("missing.tag"),
            dangling_dir.join(CACHEDIR_TAG_FILENAME),
        )
        .expect("dangling tag");
        assert!(matches!(
            inspect_build_cache_marker(&dangling_dir),
            BuildCacheMarker::InvalidTag(_, _)
        ));

        let sub_dir_tag = root.join("dir_tag");
        fs::create_dir_all(sub_dir_tag.join(CACHEDIR_TAG_FILENAME)).expect("mkdir dir_tag");
        assert!(matches!(
            inspect_build_cache_marker(&sub_dir_tag),
            BuildCacheMarker::InvalidTag(_, _)
        ));

        let fifo_dir = root.join("fifo");
        fs::create_dir(&fifo_dir).expect("mkdir fifo");
        let fifo = fifo_dir.join(CACHEDIR_TAG_FILENAME);
        let status = Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed");
        let fifo_stamp = PaperFileStamp::from_metadata(&fs::symlink_metadata(&fifo).unwrap());
        let (tx, rx) = mpsc::channel();
        let fifo_dir_clone = fifo_dir.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(inspect_build_cache_marker(&fifo_dir_clone));
        });
        let marker = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(val) => val,
            Err(_) => {
                let _ = rustix::fs::open(
                    &fifo,
                    rustix::fs::OFlags::WRONLY | rustix::fs::OFlags::NONBLOCK,
                    rustix::fs::Mode::empty(),
                );
                let _ = handle.join();
                panic!("inspect_build_cache_marker blocked on FIFO");
            }
        };
        let _ = handle.join();
        assert!(matches!(
            marker,
            BuildCacheMarker::InvalidTag(ref p, s) if p == &fifo && s == fifo_stamp
        ));
    }
    const CLEAN_ICML_TEX: &str = r#"\documentclass[10pt,twocolumn]{article}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{icml2026}
\title{Deterministic Submission Readiness}
\author{Anonymous}
\begin{document}
\maketitle
\begin{abstract}
We present a deterministic submission readiness projection for research manuscripts with hyperparameter reporting.
\end{abstract}
\section{Introduction}
This paper evaluates readiness using reproducible batch size and random seed reporting.
Figure~\ref{fig:overview} summarizes the deterministic readiness pipeline.
\begin{figure}[t]
\begin{tikzpicture}
\node[font=\small] {Encoder};
\end{tikzpicture}
\caption{Deterministic readiness overview.}
\label{fig:overview}
\end{figure}
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;

    fn write_readiness_fixture(tmp: &TempDir, main_tex: &str, meta: Option<&str>) {
        fs::write(tmp.path().join("main.tex"), main_tex).expect("write main.tex");
        fs::write(tmp.path().join("refs.bib"), "").expect("write refs.bib");
        if let Some(meta) = meta {
            fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir .tofu");
            fs::write(tmp.path().join(".tofu_paper_meta.json"), meta).expect("write meta");
        }
    }

    fn readiness_overview(tmp: &TempDir) -> PaperManuscriptOverview {
        let input = test_overview_input("readiness", &fs::canonicalize(tmp.path()).unwrap());
        let overview = analyze_paper_project(&input);
        assert!(overview.is_paper_project, "fixture must be a paper project");
        overview.manuscripts.into_iter().next().expect("manuscript")
    }

    #[test]
    fn submission_readiness_green_amber_red_and_unknown_come_from_real_gates() {
        let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;

        // Green: clean source/latex/review gates and a passing venue-policy gate.
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, CLEAN_ICML_TEX, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(
            ms.submission_readiness.verdict, "green",
            "{:#?}",
            ms.submission_readiness
        );
        assert_eq!(ms.submission_readiness.venue.as_deref(), Some("ICML 2026"));
        assert_eq!(ms.submission_readiness.year, Some(2026));
        assert_eq!(
            ms.submission_readiness
                .venue_policy
                .as_ref()
                .map(|g| g.passed),
            Some(Some(true))
        );

        // Amber: a real venue-policy warning (missing microtype) without blocking errors.
        let tmp = TempDir::new().expect("tempdir");
        let amber_tex = CLEAN_ICML_TEX.replace("\\usepackage{microtype}\n", "");
        write_readiness_fixture(&tmp, &amber_tex, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(
            ms.submission_readiness.verdict, "amber",
            "{:#?}",
            ms.submission_readiness
        );
        assert!(ms
            .submission_readiness
            .venue_policy
            .as_ref()
            .unwrap()
            .warnings
            .iter()
            .any(|w| w.contains("microtype")));

        // Red: a real venue-policy error (single column for a two-column venue).
        let tmp = TempDir::new().expect("tempdir");
        let red_tex =
            CLEAN_ICML_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
        write_readiness_fixture(&tmp, &red_tex, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(
            ms.submission_readiness.verdict, "red",
            "{:#?}",
            ms.submission_readiness
        );
        assert!(!ms.submission_readiness.blocking_gaps.is_empty());
        assert!(ms
            .submission_readiness
            .reasons
            .iter()
            .any(|r| r.contains("venue policy failed")));

        // Unknown: a PDF-only project with no review has no evaluation signal.
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(2)).expect("write pdf");
        fs::write(
            tmp.path().join("refs.bib"),
            "@article{demo, title={Demo}, author={A. Author}, year={2020}}\n",
        )
        .expect("write bib");
        let input = test_overview_input("pdf-unknown", &fs::canonicalize(tmp.path()).unwrap());
        let overview = analyze_paper_project(&input);
        let ms = overview
            .manuscripts
            .into_iter()
            .next()
            .expect("pdf manuscript");
        assert_eq!(
            ms.submission_readiness.verdict, "unknown",
            "{:#?}",
            ms.submission_readiness
        );
    }

    fn write_manuscript_dir(root: &Path, dir_rel: &str, main_tex: &str, meta: Option<&str>) {
        let dir = root.join(dir_rel);
        fs::create_dir_all(&dir).expect("mkdir manuscript dir");
        fs::write(dir.join("main.tex"), main_tex).expect("write main.tex");
        fs::write(dir.join("refs.bib"), "").expect("write refs.bib");
        if let Some(meta) = meta {
            fs::write(dir.join(".tofu_paper_meta.json"), meta).expect("write meta");
        }
    }

    #[test]
    fn multi_manuscript_summary_verdict_aggregates_all_manuscripts_and_unknown_never_passes() {
        let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
        let tmp = TempDir::new().expect("tempdir");
        write_manuscript_dir(tmp.path(), "paper_green", CLEAN_ICML_TEX, Some(icml_meta));
        let draft_tex = "\\documentclass{article}\n\\title{Second Draft Without Measurements}\n\\begin{document}\\section{Intro}Hi\\end{document}\n";
        write_manuscript_dir(tmp.path(), "paper_second", draft_tex, None);
        let canon = fs::canonicalize(tmp.path()).expect("canon");

        let full = analyze_paper_project(&test_overview_input("multi-paper", &canon));
        assert_eq!(full.manuscripts.len(), 2, "{:#?}", full.manuscripts);
        let primary = full
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper_green/main.tex"))
            .expect("primary green manuscript");
        assert_eq!(
            primary.submission_readiness.verdict, "green",
            "{:#?}",
            primary.submission_readiness
        );
        let second = full
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper_second/main.tex"))
            .expect("second draft manuscript");
        assert_ne!(
            second.submission_readiness.verdict, "green",
            "draft without measurements must not be green"
        );
        assert!(!second.submission_readiness.blocking_gaps.is_empty());

        let full_summary = summarize_paper_project(&full).expect("full summary");
        assert_eq!(
            full_summary.verdict, "red",
            "primary green + secondary red must aggregate to red, not green"
        );
        let fast_summary =
            analyze_paper_project_summary(&test_overview_input("multi-paper-fast", &canon))
                .expect("fast summary");
        assert_eq!(
            fast_summary.verdict, full_summary.verdict,
            "summary and full overview must agree on aggregated verdict"
        );
        let brief_verdicts = |papers: &[PaperBriefSummary]| {
            papers
                .iter()
                .map(|p| (p.main_tex_path.clone(), p.verdict.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            brief_verdicts(&fast_summary.papers),
            brief_verdicts(&full_summary.papers)
        );

        // Unknown never passes: `green` + `unknown` aggregates to `unknown`.
        let mut unknown_overview = full.clone();
        let unknown_ms = unknown_overview
            .manuscripts
            .iter_mut()
            .find(|m| m.main_tex_path.as_deref() == Some("paper_second/main.tex"))
            .expect("second manuscript");
        unknown_ms.submission_readiness.verdict = "unknown".to_owned();
        unknown_ms.submission_readiness.blocking_gaps.clear();
        assert_eq!(
            summarize_paper_project(&unknown_overview)
                .expect("unknown summary")
                .verdict,
            "unknown"
        );

        assert_eq!(normalize_submission_verdict(""), "unknown");
        assert_eq!(normalize_submission_verdict("maybe"), "unknown");
        assert_eq!(
            aggregate_submission_verdicts(Vec::<&'static str>::new()),
            "unknown"
        );
        assert_eq!(aggregate_submission_verdicts(["green", ""]), "unknown");
        assert_eq!(aggregate_submission_verdicts(["green", "amber"]), "amber");
        assert_eq!(aggregate_submission_verdicts(["amber", "red"]), "red");
        assert!(submission_verdict_severity("unknown") > submission_verdict_severity("green"));
        assert_eq!(
            effective_submission_verdict("green", &["gap".to_owned()]),
            "amber"
        );
        assert_eq!(effective_submission_verdict("unknown", &[]), "unknown");
    }

    #[test]
    fn completeness_appendix_and_experiment_evidence_gaps_are_never_budget_dropped() {
        let issues: Vec<PaperCheckIssue> = (0..8)
            .map(|i| PaperCheckIssue {
                severity: "error".to_owned(),
                code: format!("src_{i}"),
                message: format!("source check error {i}"),
                source_file: "main.tex".to_owned(),
                line: None,
                page_hint: None,
                source: "paper_check".to_owned(),
            })
            .collect();
        let health = PaperCheckHealth {
            paper_hash: None,
            simulated_review: None,
            review_score: None,
            review_venue: None,
            review_summary: None,
            review_decision: None,
            open_blocker_count: 8,
            warning_count: 0,
            passed_checks: false,
            issues,
            has_local_review_venue: false,
            has_local_review_issues: false,
        };
        let gate = VenueGateSummary {
            venue: Some("ICML 2026".to_owned()),
            stage: Some("submission".to_owned()),
            paper_type: Some("long".to_owned()),
            passed: Some(false),
            page_limit: Some(8),
            errors: (0..8).map(|i| format!("venue error {i}")).collect(),
            warnings: Vec::new(),
        };
        let figure_audit = tofu_research::research::figure_depth_audit::FigureAuditSummary {
            schema: "test".to_owned(),
            status: "passed".to_owned(),
            passed: true,
            verified: true,
            checked_figures: 1,
            unverified_figures: 0,
            blocking_errors: Vec::new(),
            warnings: Vec::new(),
            unknowns: Vec::new(),
            records: Vec::new(),
        };
        let appendix_gap = "completeness.appendix_missing: CCF-A long submission lacks an \\appendix; add a substantive >= 4-page appendix (proofs/formal details, full hyperparameters & compute, extended per-seed/ablation tables, qualitative error cases)".to_owned();
        let experiment_gap = "completeness.appendix_missing_substance: Appendix covers only 2/4 CCF-A verification pillars (missing: extended_results_or_ablations)".to_owned();
        let completeness = tofu_research::research::paper_depth::ManuscriptCompletenessAudit {
            schema: "test".to_owned(),
            active: true,
            passed: false,
            venue: "ICML 2026".to_owned(),
            page_limit: 8,
            body_pages: None,
            total_pages: None,
            last_body_page_words: None,
            body_words: 923,
            limitations_words: 0,
            limitations_share_pct: 0.0,
            limitations_inside_body: false,
            has_appendix: false,
            appendix_pages: None,
            appendix_sections: 0,
            appendix_words: 0,
            appendix_artifacts: 0,
            appendix_pillars_present: Vec::new(),
            appendix_pillars_missing: vec!["extended_results_or_ablations".to_owned()],
            section_anatomy: Vec::new(),
            blocking_errors: vec![appendix_gap.clone(), experiment_gap.clone()],
            warnings: Vec::new(),
            actionable_feedback: vec![appendix_gap.clone(), experiment_gap.clone()],
        };
        let readiness = derive_submission_readiness(
            Some("ICML 2026".to_owned()),
            Some(2026),
            &health,
            "compiled",
            true,
            Some(&gate),
            &figure_audit,
            Some(&completeness),
            None,
        );
        assert_eq!(readiness.verdict, "red");
        assert!(
            readiness
                .blocking_gaps
                .iter()
                .any(|g| g.contains("completeness.appendix_missing")),
            "appendix gap dropped: {:#?}",
            readiness.blocking_gaps
        );
        assert!(
            readiness
                .blocking_gaps
                .iter()
                .any(|g| g.contains("extended_results_or_ablations")),
            "experiment evidence gap dropped: {:#?}",
            readiness.blocking_gaps
        );
        assert!(
            readiness
                .next_actions
                .iter()
                .any(|a| a.contains("completeness.appendix_missing")),
            "appendix next action dropped: {:#?}",
            readiness.next_actions
        );
        assert!(
            readiness
                .next_actions
                .iter()
                .any(|a| a.contains("extended_results_or_ablations")),
            "experiment evidence next action dropped: {:#?}",
            readiness.next_actions
        );
    }

    fn panel_test_receipt(
        main_pdf_sha: &str,
        manuscript_rel: &str,
        venue: &str,
    ) -> tofu_research::research::iteration::MultiModelPanelReceipt {
        let dims = tofu_research::research::iteration::PanelDimensionScores {
            novelty_and_thesis: 8.0,
            literature_and_positioning: 7.5,
            technical_soundness: 8.0,
            experimental_rigor: 8.0,
            analysis_and_insight: 7.5,
            figures_and_visual_clarity: 8.0,
            writing_and_layout: 8.0,
        };
        let mk_rev = |id: &str, model: &str, family: &str, score: f64| {
            tofu_research::research::iteration::PanelReviewerVerdict {
                reviewer_id: id.to_string(),
                role: "pc_reviewer".to_string(),
                model_id: model.to_string(),
                creator_family: family.to_string(),
                provider_id: None,
                vision_inspected: true,
                venue_overall: score,
                confidence: 4.0,
                decision: "accept".to_string(),
                novelty_verdict: tofu_research::research::iteration::NoveltyVerdict::SolidAdvance,
                dimensions: dims.clone(),
                section_audits: BTreeMap::new(),
                strengths: vec!["Strong empirical scaling evidence".to_string()],
                fatal_flaws: Vec::new(),
                major_weaknesses: Vec::new(),
                minor_weaknesses: Vec::new(),
                missing_references: Vec::new(),
                recommended_action: Some(
                    tofu_research::research::iteration::IterationAction::AcceptReady,
                ),
                summary: "Clear CCF-A accept.".to_string(),
            }
        };
        tofu_research::research::iteration::evaluate_multi_model_panel(
            venue,
            main_pdf_sha,
            manuscript_rel,
            1_700_000_000_000,
            Some("muse-ember-1.1"),
            vec![
                mk_rev("r1", "deepseek-v4.1-flash", "deepseek", 7.5),
                mk_rev("r2", "gpt-5.4", "openai", 8.0),
            ],
            tofu_research::research::iteration::AreaChairSynthesis {
                model_id: "gemini-3.5-pro".to_string(),
                creator_family: "google".to_string(),
                decision: "accept".to_string(),
                venue_overall: 7.5,
                rationale: "Unanimous CCF-A acceptance.".to_string(),
                fatal_flaws: Vec::new(),
                revision_plan: Vec::new(),
                recommended_action: Some(
                    tofu_research::research::iteration::IterationAction::AcceptReady,
                ),
            },
            false,
        )
    }

    /// Fixture: subdirectory manuscript with a verified external figure, a
    /// negative local review (reject, no blockers) and a SHA-bound accepted
    /// panel receipt that currently turns the verdict green.
    fn write_panel_receipt_fixture(
        tmp: &TempDir,
        meta_venue: &str,
    ) -> (
        std::path::PathBuf,
        tofu_research::research::iteration::MultiModelPanelReceipt,
    ) {
        let meta = format!(
            r#"{{"venue":"{meta_venue}","stage":"submission","paper_type":"long","entry_tex":"main.tex"}}"#
        );
        let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
            "\\section{Introduction}",
            "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
        );
        write_paper_fixture(tmp.path(), "paper/.tofu_paper_meta.json", meta);
        write_paper_fixture(tmp.path(), "paper/main.tex", &tex_with_ext_fig);
        write_paper_fixture(tmp.path(), "paper/refs.bib", "");
        let main_pdf = sample_pdf_bytes(6);
        write_paper_fixture(tmp.path(), "paper/main.pdf", &main_pdf);
        let fig_pdf = sample_pdf_bytes(1);
        write_paper_fixture(tmp.path(), "paper/figs/result_curve.pdf", &fig_pdf);
        write_paper_fixture(
            tmp.path(),
            "paper/paper_review.json",
            r#"{"venue":"ICML 2026","overall_rating":"3/10","decision":"reject","summary":"The claim is unsupported."}"#,
        );
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let fig_sha = crate::figure_audit_receipt::sha256_file_hex(
            &canon.join("paper/figs/result_curve.pdf"),
        )
        .expect("fig sha");
        let receipt_entry = crate::figure_audit_receipt::FigureAuditReceiptEntry {
            asset_rel_path: "paper/figs/result_curve.pdf".to_string(),
            asset_sha256: fig_sha,
            figure_label: Some("fig:result".to_string()),
            role: tofu_research::research::figure_depth_audit::FigureRole::ResultChart,
            printed_width_mm: Some(82.0),
            native_width_pt: Some(240.0),
            native_height_pt: Some(150.0),
            box_count: None,
            concrete_examples: None,
            has_quantitative_values: Some(true),
            labels: vec!["Accuracy".to_string()],
            label_budget_chars: Some(20),
            is_decorative_only: false,
            prose_chars: 0,
            caption_dependent: false,
            panel_width_fraction: 1.0,
            panel_gutter_cm: 0.4,
            panel_vertical_alignment:
                tofu_research::research::figure_depth_audit::PanelAlignment::Center,
            font_size_pt: 8.2,
            palette: tofu_research::research::figures::PalettePreset::Editorial,
            text_overlaps: 0,
            graphic_overlaps: 0,
            edge_clipped: false,
            t2i_assisted: false,
            measured_at_ms: 1_700_000_000_000,
        };
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), receipt_entry)
            .expect("write figure receipt");
        let main_pdf_sha =
            crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/main.pdf"))
                .expect("main pdf sha");
        let receipt = panel_test_receipt(&main_pdf_sha, "paper/main.pdf", "ICML 2026");
        write_paper_fixture(
            tmp.path(),
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&receipt).expect("receipt json"),
        );
        (canon, receipt)
    }

    fn manuscript_readiness<'a>(
        overview: &'a PaperProjectOverview,
        rel: &str,
    ) -> &'a SubmissionReadiness {
        &overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some(rel))
            .expect("manuscript")
            .submission_readiness
    }

    #[test]
    fn stale_or_version_mismatched_panel_receipt_never_passes() {
        // Baseline: fresh PDF + matching manuscript + matching venue -> accepted panel overrides the local reject.
        let fresh = TempDir::new().expect("tempdir");
        let (canon, _receipt) = write_panel_receipt_fixture(&fresh, "ICML 2026");
        let base = analyze_paper_project(&test_overview_input("panel-fresh", &canon));
        let base_ms = manuscript_readiness(&base, "paper/main.tex");
        assert!(base_ms.multi_model_panel.is_some());
        assert_eq!(base_ms.verdict, "green", "{:#?}", base_ms);
        let base_summary = summarize_paper_project(&base).expect("fresh summary");
        assert_eq!(
            base_summary.review_score.as_deref(),
            Some("7.5/10"),
            "panel score must override the old 3/10 local review"
        );
        let base_fast =
            analyze_paper_project_summary(&test_overview_input("panel-fresh-fast", &canon))
                .expect("fresh fast summary");
        assert_eq!(
            base_fast.review_score, base_summary.review_score,
            "fast summary must report the panel 7.5/10, not the old 3/10 local score"
        );
        assert_eq!(base_fast.verdict, base_summary.verdict);

        // Version changed after the reviewed PDF: source newer than PDF -> old receipt is stale.
        let f = fs::File::options()
            .write(true)
            .open(canon.join("paper/main.tex"))
            .expect("open tex");
        f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
            .expect("touch source");
        let stale = analyze_paper_project(&test_overview_input("panel-stale", &canon));
        assert!(
            stale
                .manuscripts
                .iter()
                .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
                .expect("stale manuscript")
                .pdf_is_stale
        );
        let stale_ms = manuscript_readiness(&stale, "paper/main.tex");
        assert!(
            stale_ms.multi_model_panel.is_none(),
            "stale panel receipt must be rejected after source version change"
        );
        assert_ne!(stale_ms.verdict, "green", "{:#?}", stale_ms);
        assert_eq!(stale_ms.verdict, "red");
        let stale_summary =
            analyze_paper_project_summary(&test_overview_input("panel-stale-fast", &canon))
                .expect("fast summary");
        assert_eq!(stale_summary.verdict, "red");
        let stale_full_summary = summarize_paper_project(&stale).expect("summary");
        assert_eq!(stale_full_summary.verdict, "red");
        assert_eq!(
            stale_summary.review_score.as_deref(),
            Some("3/10"),
            "rejected stale panel must fall back to the local 3/10 review"
        );
        assert_eq!(stale_summary.review_score, stale_full_summary.review_score);

        // Venue switched after the receipt: ICML 2026 receipt cannot govern ICML 2027.
        let switched = TempDir::new().expect("tempdir");
        let (switched_canon, _) = write_panel_receipt_fixture(&switched, "ICML 2027");
        let venue_overview =
            analyze_paper_project(&test_overview_input("panel-venue", &switched_canon));
        let venue_ms = manuscript_readiness(&venue_overview, "paper/main.tex");
        assert_eq!(venue_ms.venue.as_deref(), Some("ICML 2027"));
        assert!(
            venue_ms.multi_model_panel.is_none(),
            "receipt bound to another venue edition must not apply"
        );
        assert_ne!(venue_ms.verdict, "green", "{:#?}", venue_ms);
    }

    #[test]
    fn panel_receipt_uses_meta_year_and_normalizes_two_and_four_digit_venue_years() {
        let tmp = TempDir::new().expect("tempdir");
        let (canon, receipt) = write_panel_receipt_fixture(&tmp, "ICML 2026");
        let meta = |venue: &str, year_json: &str| {
            format!(
                r#"{{"venue":"{venue}","year":{year_json},"stage":"submission","paper_type":"long","entry_tex":"main.tex"}}"#
            )
        };
        let analyze_panel = |id: &str| {
            let ov = analyze_paper_project(&test_overview_input(id, &canon));
            let ms = manuscript_readiness(&ov, "paper/main.tex");
            (ms.multi_model_panel.is_some(), ms.verdict.clone())
        };

        // `meta.year` (venue label without a year) must govern the panel venue year:
        // an ICML 2026 receipt cannot pass for meta venue ICML + meta.year 2027.
        write_paper_fixture(
            canon.as_path(),
            "paper/.tofu_paper_meta.json",
            meta("ICML", "2027"),
        );
        let (panel_applied, verdict) = analyze_panel("panel-meta-year-mismatch");
        assert!(
            !panel_applied,
            "ICML 2027 must reject an ICML 2026 receipt resolved via meta.year"
        );
        assert_ne!(verdict, "green");

        // The same meta.year 2026 accepted (numeric and string spellings) applies the receipt.
        for year_json in ["2026", "\"2026\""] {
            write_paper_fixture(
                canon.as_path(),
                "paper/.tofu_paper_meta.json",
                meta("ICML", year_json),
            );
            let (panel_applied, _) = analyze_panel("panel-meta-year-match");
            assert!(
                panel_applied,
                "meta.year={year_json} must accept the ICML 2026 receipt"
            );
        }

        // Two-digit / apostrophe spellings unify with four-digit editions.
        let mut icml_apostrophe = receipt.clone();
        icml_apostrophe.venue = "ICML'26".to_owned();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&icml_apostrophe).expect("json"),
        );
        write_paper_fixture(
            canon.as_path(),
            "paper/.tofu_paper_meta.json",
            meta("ICML", "2026"),
        );
        assert!(
            analyze_panel("panel-apostrophe-receipt").0,
            "ICML'26 receipt must match ICML 2026 target"
        );
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&receipt).expect("json"),
        );
        write_paper_fixture(
            canon.as_path(),
            "paper/.tofu_paper_meta.json",
            meta("ICML'26", "null"),
        );
        assert!(
            analyze_panel("panel-apostrophe-target").0,
            "ICML 2026 receipt must match ICML'26 target"
        );

        // AAAI-27 and AAAI 2027 are the same edition; AAAI 2026 is a different one.
        let mut aaai27 = receipt.clone();
        aaai27.venue = "AAAI-27".to_owned();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&aaai27).expect("json"),
        );
        write_paper_fixture(
            canon.as_path(),
            "paper/.tofu_paper_meta.json",
            meta("AAAI 2027", "null"),
        );
        assert!(analyze_panel("panel-aaai27-match").0);
        let mut aaai26 = receipt.clone();
        aaai26.venue = "AAAI 2026".to_owned();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&aaai26).expect("json"),
        );
        assert!(
            !analyze_panel("panel-aaai26-mismatch").0,
            "AAAI 2027 must reject an AAAI 2026 receipt"
        );
    }

    #[test]
    fn panel_receipt_with_unknown_decision_or_wrong_manuscript_never_passes() {
        let tmp = TempDir::new().expect("tempdir");
        let (canon, receipt) = write_panel_receipt_fixture(&tmp, "ICML 2026");

        // Unrecognized consensus decision with accepted_ccfa=true is unknown, never a pass.
        let mut unknown_decision = receipt.clone();
        unknown_decision.consensus_decision = "totally_unknown_decision".to_owned();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&unknown_decision).expect("json"),
        );
        let ov = analyze_paper_project(&test_overview_input("panel-unknown-decision", &canon));
        let ms = manuscript_readiness(&ov, "paper/main.tex");
        assert!(ms.multi_model_panel.is_none());
        assert_ne!(ms.verdict, "green", "{:#?}", ms);

        // Accepted flag contradicted by fatal flaws is incoherent, never a pass.
        let mut flawed = receipt.clone();
        flawed.fatal_flaws.push("unresolved fatal flaw".to_owned());
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&flawed).expect("json"),
        );
        let ov = analyze_paper_project(&test_overview_input("panel-flawed", &canon));
        let ms = manuscript_readiness(&ov, "paper/main.tex");
        assert!(ms.multi_model_panel.is_none());
        assert_ne!(ms.verdict, "green", "{:#?}", ms);

        // Receipt naming another manuscript cannot be reused here.
        let mut other_manuscript = receipt.clone();
        other_manuscript.manuscript_rel_path = "paper_other/main.pdf".to_owned();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&other_manuscript).expect("json"),
        );
        let ov = analyze_paper_project(&test_overview_input("panel-other-ms", &canon));
        let ms = manuscript_readiness(&ov, "paper/main.tex");
        assert!(ms.multi_model_panel.is_none());
        assert_ne!(ms.verdict, "green", "{:#?}", ms);

        // Legacy receipt with empty manuscript identity is unknown, never a pass.
        let mut anonymous = receipt.clone();
        anonymous.manuscript_rel_path = String::new();
        write_paper_fixture(
            &canon,
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&anonymous).expect("json"),
        );
        let ov = analyze_paper_project(&test_overview_input("panel-anon-ms", &canon));
        let ms = manuscript_readiness(&ov, "paper/main.tex");
        assert!(ms.multi_model_panel.is_none());
        assert_ne!(ms.verdict, "green", "{:#?}", ms);
    }

    #[test]
    fn submission_readiness_blocks_figure_audit_failures_even_when_paper_check_is_clean() {
        let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
        let long_prose = "This deterministic pipeline summary explains every stage in a long paragraph that makes the figure unreadable without reading the caption and crowds the canvas beyond the house prose budget.";
        let prose_tex = CLEAN_ICML_TEX.replace(
            r"\node[font=\small] {Encoder};",
            &format!(r"\node[font=\small] {{{long_prose}}};"),
        );
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, &prose_tex, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(ms.check_health.open_blocker_count, 0);
        assert_eq!(ms.check_health.warning_count, 0);
        assert_eq!(ms.submission_readiness.figure_audit.status, "failed");
        assert_eq!(
            ms.submission_readiness.verdict, "red",
            "{:#?}",
            ms.submission_readiness
        );
        assert!(ms
            .submission_readiness
            .figure_audit
            .blocking_errors
            .iter()
            .any(|e| e.contains("large_prose_block")));

        let panel_tex = CLEAN_ICML_TEX.replace(
            "\\begin{tikzpicture}\n\\node[font=\\small] {Encoder};\n\\end{tikzpicture}",
            "\\begin{tikzpicture}\n\\begin{minipage}[t]{0.05\\linewidth}\\tiny First panel\\end{minipage}\\hspace{0.01cm}\\begin{minipage}[t]{0.05\\linewidth}\\tiny Second panel\\end{minipage}\n\\end{tikzpicture}",
        );
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, &panel_tex, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(ms.check_health.open_blocker_count, 0);
        assert_eq!(
            ms.submission_readiness.verdict, "red",
            "{:#?}",
            ms.submission_readiness
        );
        let errors = ms
            .submission_readiness
            .figure_audit
            .blocking_errors
            .join("\n");
        for code in [
            "caption_dependent_meaning",
            "narrow_panel",
            "top_aligned_panel",
            "cramped_panel",
            "font_below_house_style",
        ] {
            assert!(errors.contains(code), "missing {code}: {errors}");
        }
    }

    #[test]
    fn submission_readiness_marks_missing_figure_metrics_unverified_and_never_green() {
        let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
        let raster_tex = CLEAN_ICML_TEX.replace(
            "\\begin{tikzpicture}\n\\node[font=\\small] {Encoder};\n\\end{tikzpicture}",
            "\\includegraphics{figures/plot.png}",
        );
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, &raster_tex, Some(icml_meta));
        fs::create_dir_all(tmp.path().join("figures")).expect("mkdir figures");
        fs::write(tmp.path().join("figures/plot.png"), b"\x89PNG\r\n\x1a\n").expect("write png");
        let ms = readiness_overview(&tmp);
        assert_eq!(ms.submission_readiness.figure_audit.status, "unverified");
        assert!(ms.submission_readiness.figure_audit.unverified_figures > 0);
        assert_ne!(ms.submission_readiness.verdict, "green");
        assert_eq!(ms.submission_readiness.verdict, "red");
        assert!(ms
            .submission_readiness
            .figure_audit
            .blocking_errors
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
    }

    #[test]
    fn submission_readiness_passing_figures_can_be_green() {
        let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, CLEAN_ICML_TEX, Some(icml_meta));
        let ms = readiness_overview(&tmp);
        assert_eq!(ms.submission_readiness.figure_audit.status, "passed");
        assert!(ms.submission_readiness.figure_audit.passed);
        assert!(ms.submission_readiness.figure_audit.verified);
        assert_eq!(ms.submission_readiness.verdict, "green");
    }

    #[test]
    fn submission_override_records_force_submit_without_rewriting_red_verdict() {
        let tmp = TempDir::new().expect("tempdir");
        let red_tex =
            CLEAN_ICML_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
        write_readiness_fixture(
            &tmp,
            &red_tex,
            Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
        );
        let canon = fs::canonicalize(tmp.path()).unwrap();
        let before = readiness_overview(&tmp);
        assert_eq!(before.submission_readiness.verdict, "red");
        assert!(before.submission_readiness.user_override.is_none());

        let doc = fs::canonicalize(tmp.path())
            .unwrap()
            .join(SUBMISSION_OVERRIDE_REL_PATH);
        fs::create_dir_all(doc.parent().unwrap()).expect("mkdir");
        fs::write(
            &doc,
            serde_json::to_vec(&serde_json::json!({
                "schema": SUBMISSION_OVERRIDE_SCHEMA,
                "manuscripts": {
                    before.id.clone(): {
                        "force_submit": true,
                        "reason": "紧急截止，先投出去（投炸弹）",
                        "updated_at_ms": 1_700_000_001_000i64,
                    }
                }
            }))
            .unwrap(),
        )
        .expect("write override");
        let overview = analyze_paper_project(&test_overview_input("override", &canon));
        let ms = overview.manuscripts.into_iter().next().expect("manuscript");
        assert_eq!(ms.submission_readiness.verdict, "red");
        let user = ms
            .submission_readiness
            .user_override
            .as_ref()
            .expect("override");
        assert!(user.force_submit);
        assert!(user.reason.contains("投炸弹"));
        assert!(ms
            .submission_readiness
            .reasons
            .iter()
            .any(|r| r.contains("force_submit=true")));
        assert!(ms
            .submission_readiness
            .next_actions
            .iter()
            .any(|a| a.contains("verdict stays red")));
    }

    #[test]
    fn submission_readiness_passes_through_simulated_review_and_drives_red_from_rejection() {
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(
            &tmp,
            CLEAN_ICML_TEX,
            Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
        );
        fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir .tofu");
        fs::write(
            tmp.path().join(".tofu/paper_review.json"),
            serde_json::to_vec(&serde_json::json!({
                "venue": "ICML",
                "overall_rating": "3/10",
                "summary": "The core claim is unsupported by the ablation.",
                "decision": "reject",
                "blockers": ["Main ablation table is missing."]
            }))
            .unwrap(),
        )
        .expect("write review");
        let ms = readiness_overview(&tmp);
        assert_eq!(
            ms.submission_readiness.verdict, "red",
            "{:#?}",
            ms.submission_readiness
        );
        let review = ms
            .submission_readiness
            .simulated_review
            .as_ref()
            .expect("simulated review");
        assert!(review.simulated);
        assert_eq!(review.source, "paper_review_receipt");
        assert_eq!(review.venue.as_deref(), Some("ICML"));
        assert_eq!(review.overall_score.as_deref(), Some("3/10"));
        assert_eq!(review.decision.as_deref(), Some("reject"));
        assert!(review
            .summary
            .as_deref()
            .unwrap_or("")
            .contains("unsupported"));
        assert!(review
            .weaknesses
            .iter()
            .any(|w| w.contains("ablation table")));
        assert!(ms
            .submission_readiness
            .reasons
            .iter()
            .any(|r| r.contains("simulated review")));
    }

    fn policy_fixture_json(document_status: &str, rules: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "schema": "tofu.venue_submission_policies.v1",
            "document_status": document_status,
            "venues": [{
                "venue_id": "venue-a",
                "display_name": "Venue A",
                "edition": "2027",
                "status": "verified",
                "rules": rules
            }]
        })
    }

    fn fulfilled_rule(id: &str, limit: u32) -> serde_json::Value {
        serde_json::json!({
            "rule_id": id,
            "limit": limit,
            "counted_roles": ["first", "coauthor"],
            "counted_states": ["submitted"],
            "status": "verified"
        })
    }

    #[test]
    fn submission_policy_summary_marks_unknown_partial_and_limit_exceeded() {
        use tofu_research::research::submission_policy::{
            AuthorIdentity, AuthorRole, HistoryEntry, LedgerAuthor, PolicyFile, SubmissionState,
        };
        let authors = vec![AuthorIdentity {
            author_id: "alice".to_owned(),
            orcid: Some("0000-0001".to_owned()),
            openreview_email: None,
        }];
        let ledger_one = vec![HistoryEntry {
            venue: "venue-a".to_owned(),
            cycle: Some("2027".to_owned()),
            authors_roles: vec![LedgerAuthor {
                author_ref: "orcid:0000-0001".to_owned(),
                role: AuthorRole::First,
            }],
            state: SubmissionState::Submitted,
        }];

        // Unknown: bundled policy is only partially verified and lacks rule data —
        // counts must stay null, never 0, and the status is never green/ok.
        let bundled = tofu_research::research::submission_policy::bundled_policy_file()
            .expect("bundled policy");
        let unknown = derive_submission_policy_summary("acl-arr", &authors, &[], Some(&bundled));
        assert_eq!(unknown.status, "unknown", "{unknown:?}");
        assert!(unknown.unknown && !unknown.limit_exceeded);
        assert!(unknown
            .counts
            .iter()
            .all(|c| c["counted"].is_null() && c["status"] == "unknown"));

        // Partial: one verified rule with real counts plus one rule missing data.
        let partial_file: PolicyFile = serde_json::from_value(policy_fixture_json(
            "verified",
            serde_json::json!([
                fulfilled_rule("total", 5),
                {"rule_id": "no_limit", "status": "verified"}
            ]),
        ))
        .expect("partial fixture");
        let partial =
            derive_submission_policy_summary("venue-a", &authors, &[], Some(&partial_file));
        assert_eq!(partial.status, "partial", "{partial:?}");
        assert!(partial.unknown && !partial.limit_exceeded);
        assert!(partial.counts.iter().any(|c| c["counted"] == 0));
        assert!(partial.counts.iter().any(|c| c["counted"].is_null()));

        // Limit exceeded: verified rule with limit 1 and one counted submission.
        let limit_file: PolicyFile = serde_json::from_value(policy_fixture_json(
            "verified",
            serde_json::json!([fulfilled_rule("total", 1)]),
        ))
        .expect("limit fixture");
        let exceeded =
            derive_submission_policy_summary("venue-a", &authors, &ledger_one, Some(&limit_file));
        assert_eq!(exceeded.status, "limit_exceeded", "{exceeded:?}");
        assert!(exceeded.limit_exceeded && !exceeded.unknown);
        assert!(exceeded
            .findings
            .iter()
            .any(|f| f["kind"] == "limit_exceeded"));
    }

    #[test]
    fn overview_mounts_submission_policy_only_when_venue_and_authors_exist() {
        // Venue + extracted author -> deterministic block; unknown venue policy stays unknown.
        let named_tex = CLEAN_ICML_TEX.replace("\\author{Anonymous}", "\\author{Alice Zhang}");
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(
            &tmp,
            &named_tex,
            Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
        );
        let ms = readiness_overview(&tmp);
        let policy = ms
            .submission_policy
            .as_ref()
            .expect("venue + authors must mount submission_policy");
        assert_eq!(policy.venue, "ICML 2026", "{policy:?}");
        assert_eq!(policy.status, "unknown", "{policy:?}");
        assert!(policy.unknown && !policy.limit_exceeded);
        assert!(policy
            .findings
            .iter()
            .any(|f| f["kind"] == "missing_venue_policy"));
        assert!(!policy.counts.iter().any(|c| c["counted"] == 0));

        // No venue -> no policy block (legacy overview unchanged).
        let no_venue_tex = r#"\documentclass{article}
\title{Neutral Manuscript}
\author{Alice Zhang}
\begin{document}
\maketitle
\begin{abstract}
A neutral manuscript without any venue reference.
\end{abstract}
\section{Introduction}
This paper reports readiness checks.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;
        let tmp = TempDir::new().expect("tempdir");
        write_readiness_fixture(&tmp, no_venue_tex, None);
        let ms = readiness_overview(&tmp);
        assert!(ms.submission_policy.is_none(), "{:?}", ms.submission_policy);

        // PDF-only manuscript -> no authors -> no policy block.
        let tmp = TempDir::new().expect("tempdir");
        fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(2)).expect("write pdf");
        let input = test_overview_input("policy-none", &fs::canonicalize(tmp.path()).unwrap());
        let overview = analyze_paper_project(&input);
        assert!(overview
            .manuscripts
            .iter()
            .all(|m| m.submission_policy.is_none()));
    }
    fn write_paper_fixture(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(path, content.as_ref()).expect("write");
    }

    const BROKEN_SIBLING_BODY: &str = r#"
\label{sec:dup}
\label{sec:dup}
\begin{figure}\includegraphics{figures/missing_sibling_figure.pdf}\caption{Broken.}\label{fig:missing}\end{figure}
\todo{broken sibling copy must not contribute}
"#;

    fn broken_copy_tex() -> String {
        CLEAN_ICML_TEX.replace("\\end{document}", "").to_owned()
            + BROKEN_SIBLING_BODY
            + "\\end{document}\n"
    }

    #[test]
    fn declared_green_entry_stays_green_with_bad_sibling_and_mirror_copies() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"paper/acl2027/main.tex"}"#;
        write_paper_fixture(tmp.path(), ".tofu_paper_meta.json", meta);
        write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", CLEAN_ICML_TEX);
        write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let base = analyze_paper_project(&test_overview_input("declared-base", &canon));
        let base_ms = base
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
            .expect("declared manuscript");
        assert_eq!(base_ms.submission_readiness.verdict, "green");
        assert_eq!(base_ms.check_health.open_blocker_count, 0);
        assert_eq!(base_ms.check_health.warning_count, 0);
        assert_eq!(
            base.primary_manuscript_id.as_deref(),
            Some(base_ms.id.as_str())
        );

        let broken = broken_copy_tex();
        write_paper_fixture(tmp.path(), "paper/main.tex", &broken);
        write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(4));
        write_paper_fixture(tmp.path(), "paper/anonymous_submission/main.tex", &broken);
        write_paper_fixture(
            tmp.path(),
            "paper/anonymous_submission/appendix.tex",
            "\\label{sec:dup}\n\\label{app:dup}\n\\label{app:dup}\n",
        );
        write_paper_fixture(tmp.path(), "paper/legacy/main.tex", &broken);
        write_paper_fixture(
            tmp.path(),
            "paper/acl2027/sections/orphan_copy.tex",
            "\\label{sec:dup}\n\\label{sec:orphan}\n\\label{sec:orphan}\n",
        );

        let with_copies = analyze_paper_project(&test_overview_input("declared-copies", &canon));
        let ms = with_copies
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
            .expect("declared manuscript survives copies");
        let issue_key = |m: &PaperManuscriptOverview| -> Vec<(String, String, String)> {
            m.check_health
                .issues
                .iter()
                .map(|i| (i.severity.clone(), i.code.clone(), i.source_file.clone()))
                .collect()
        };
        assert_eq!(issue_key(ms), issue_key(base_ms));
        assert_eq!(ms.submission_readiness.verdict, "green");
        assert_eq!(ms.check_health.open_blocker_count, 0);
        assert_eq!(ms.check_health.warning_count, 0);
        assert!(
            ms.check_health.issues.is_empty(),
            "{:?}",
            ms.check_health.issues
        );
        assert!(ms
            .source_files
            .iter()
            .all(|f| f.path.starts_with("paper/acl2027/")));
        assert_eq!(
            with_copies.primary_manuscript_id.as_deref(),
            Some(ms.id.as_str())
        );
        let summary =
            analyze_paper_project_summary(&test_overview_input("declared-summary", &canon))
                .expect("summary");
        assert_eq!(summary.manuscript_id, ms.id);
        assert_eq!(summary.verdict, "green");
    }
    #[test]
    fn declared_broken_entry_is_red_even_when_sibling_copy_is_clean() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"paper/acl2027/main.tex"}"#;
        write_paper_fixture(tmp.path(), ".tofu_paper_meta.json", meta);
        let broken = CLEAN_ICML_TEX
            .replace(
                "\\section{Introduction}",
                "\\section{Introduction}\n\\label{sec:dup}\n\\label{sec:dup}",
            )
            .replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
        write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", &broken);
        write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
        write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
        write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(4));
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let overview = analyze_paper_project(&test_overview_input("declared-red", &canon));
        let ms = overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
            .expect("declared manuscript");
        assert_eq!(
            ms.submission_readiness.verdict, "red",
            "{:#?}",
            ms.submission_readiness
        );
        assert!(ms.check_health.open_blocker_count > 0);
        assert!(ms
            .submission_readiness
            .reasons
            .iter()
            .any(|r| r.contains("venue policy failed")));
    }

    #[test]
    fn multi_paper_project_lists_distinct_declared_and_undeclared_targets() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
        write_paper_fixture(tmp.path(), "paper/acl2027/.tofu_paper_meta.json", meta);
        write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", CLEAN_ICML_TEX);
        write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
        write_paper_fixture(tmp.path(), "paper3/.tofu_paper_meta.json", meta);
        let second = CLEAN_ICML_TEX.replace(
            "Deterministic Submission Readiness",
            "Second Distinct Paper Title",
        );
        write_paper_fixture(tmp.path(), "paper3/main.tex", &second);
        write_paper_fixture(tmp.path(), "paper3/refs.bib", "");
        let third = CLEAN_ICML_TEX.replace(
            "Deterministic Submission Readiness",
            "Third Distinct Paper Title",
        );
        write_paper_fixture(tmp.path(), "c4l/paper/main.tex", &third);
        write_paper_fixture(tmp.path(), "c4l/paper/refs.bib", "");
        write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
        write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(5));
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let overview = analyze_paper_project(&test_overview_input("multi-declared", &canon));
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from([
                "paper/acl2027/main.tex",
                "paper3/main.tex",
                "c4l/paper/main.tex",
            ]),
            "{:?}",
            overview
                .manuscripts
                .iter()
                .map(|m| (
                    m.main_tex_path.as_deref(),
                    m.submission_readiness.verdict.as_str()
                ))
                .collect::<Vec<_>>()
        );
        let primary = overview
            .manuscripts
            .iter()
            .find(|m| Some(m.id.as_str()) == overview.primary_manuscript_id.as_deref())
            .expect("primary");
        assert!(
            primary.main_tex_path.as_deref() == Some("paper/acl2027/main.tex")
                || primary.main_tex_path.as_deref() == Some("paper3/main.tex"),
            "declared entry must be primary: {:?}",
            primary.main_tex_path
        );
        let summary =
            analyze_paper_project_summary(&test_overview_input("multi-declared-summary", &canon))
                .expect("summary");
        assert_eq!(summary.manuscript_count, 3);
        assert_eq!(summary.papers.len(), 3);
    }

    #[test]
    fn entry_tex_declaration_rejects_unsafe_paths() {
        assert_eq!(
            crate::tex_diagnostics::normalize_entry_tex_rel("paper/acl2027/main.tex").as_deref(),
            Some("paper/acl2027/main.tex")
        );
        for bad in [
            "",
            "../escape/main.tex",
            "/abs/main.tex",
            "paper/./main.tex",
            "paper\\main.tex",
            "paper/main",
            "paper/../other/main.tex",
        ] {
            assert!(
                crate::tex_diagnostics::normalize_entry_tex_rel(bad).is_none(),
                "unsafe entry_tex accepted: {bad:?}"
            );
        }
    }
    #[test]
    fn pdf_figure_measurement_sidecar_verifies_and_fails_closed() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
        let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
            "\\section{Introduction}",
            "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
        );
        let write_file = |rel: &str, content: &[u8]| {
            let path = tmp.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(&path, content).expect("write");
        };
        write_file("paper/.tofu_paper_meta.json", meta.as_bytes());
        write_file("paper/main.tex", tex_with_ext_fig.as_bytes());
        write_file("paper/refs.bib", b"");
        write_file("paper/main.pdf", &sample_pdf_bytes(6));
        let fig_pdf = sample_pdf_bytes(1);
        write_file("paper/figs/result_curve.pdf", &fig_pdf);
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let fig_sha = crate::figure_audit_receipt::sha256_file_hex(
            &canon.join("paper/figs/result_curve.pdf"),
        )
        .expect("figure sha");

        let base_row = || {
            serde_json::json!({
                "figure_label": "fig:result",
                "source_pdf": "paper/figs/result_curve.pdf",
                "source_pdf_sha256": fig_sha.clone(),
                "measurement_tool": "pymupdf",
                "measurement_tool_version": "1.24.10",
                "measurement_method": "pymupdf-drawings-and-text-spans",
                "measured_at": "2026-12-20T00:00:00Z",
                "metrics": {
                    "prose_chars": 88,
                    "caption_dependent": false,
                    "panel_width_fraction": 0.904,
                    "panel_gutter_cm": 0.0,
                    "panel_vertical_alignment": "center",
                    "font_size_pt": 7.5,
                    "palette": "editorial"
                }
            })
        };
        let finalize = |mut row: Value| -> Value {
            let checksum = crate::figure_measurements::canonical_row_checksum(&row)
                .expect("canonical checksum");
            row["checksum_sha256"] = serde_json::json!(checksum);
            row
        };
        let write_sidecar = |rel: &str, manuscript: &str, row: Value| {
            let file = serde_json::json!({
                "schema": crate::figure_measurements::FIGURE_MEASUREMENTS_SCHEMA,
                "manuscript": manuscript,
                "figures": [row],
            });
            write_file(
                rel,
                serde_json::to_string_pretty(&file)
                    .expect("json")
                    .as_bytes(),
            );
        };
        let audit_state = |id: &str| -> (bool, String, Vec<String>, String) {
            let overview = analyze_paper_project(&test_overview_input(id, &canon));
            let ms = overview
                .manuscripts
                .iter()
                .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
                .expect("manuscript");
            let fa = &ms.submission_readiness.figure_audit;
            (
                fa.verified,
                fa.status.clone(),
                fa.blocking_errors.clone(),
                ms.submission_readiness.verdict.clone(),
            )
        };

        let (verified, status, blockers, verdict) = audit_state("meas-missing");
        assert!(!verified);
        assert_eq!(status, "unverified");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");

        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            finalize(base_row()),
        );
        let (verified, status, blockers, verdict) = audit_state("meas-valid");
        assert!(verified, "{blockers:#?}");
        assert_eq!(status, "passed", "{blockers:#?}");
        assert!(!blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "green", "{blockers:#?}");

        // Validated sidecar takes precedence over a receipt (even a defect-bearing one).
        let defective_receipt = serde_json::json!({
            "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
            "entries": {
                "figs/result_curve.pdf": {
                    "asset_rel_path": "figs/result_curve.pdf",
                    "asset_sha256": fig_sha.clone(),
                    "figure_label": "fig:result",
                    "role": "result_chart",
                    "printed_width_mm": 82.0,
                    "native_width_pt": 240.0,
                    "native_height_pt": 150.0,
                    "box_count": null,
                    "concrete_examples": null,
                    "has_quantitative_values": true,
                    "labels": ["Accuracy"],
                    "label_budget_chars": null,
                    "is_decorative_only": false,
                    "prose_chars": 88,
                    "caption_dependent": false,
                    "panel_width_fraction": 0.904,
                    "panel_gutter_cm": 0.353,
                    "panel_vertical_alignment": "center",
                    "font_size_pt": 7.5,
                    "palette": "editorial",
                    "text_overlaps": 9,
                    "graphic_overlaps": 9,
                    "edge_clipped": true,
                    "t2i_assisted": true,
                    "measured_at_ms": 1_700_000_000_000_i64
                }
            }
        });
        write_file(
            "paper/.tofu/figure_audits.json",
            &serde_json::to_vec(&defective_receipt).expect("json"),
        );
        let (verified, status, blockers, verdict) = audit_state("meas-sidecar-priority");
        assert!(verified, "{blockers:#?}");
        assert_eq!(status, "passed", "{blockers:#?}");
        assert_eq!(verdict, "green", "{blockers:#?}");
        fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove receipt");

        // Both figure and figure* floats are accepted; multi-graphic binds primary.
        let star_tex = tex_with_ext_fig
            .replace("\\begin{figure}[t]", "\\begin{figure*}[t]")
            .replace("\\end{figure}", "\\end{figure*}");
        write_file("paper/main.tex", star_tex.as_bytes());
        let (verified, _, blockers, _) = audit_state("meas-figure-star");
        assert!(verified, "figure* must be accepted: {blockers:#?}");
        write_file("paper/figs/second.pdf", &sample_pdf_bytes(2));
        let multi_tex = star_tex.replace(
            "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}",
            "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\includegraphics[width=0.4\\linewidth]{figs/second.pdf}",
        );
        write_file("paper/main.tex", multi_tex.as_bytes());
        let (verified, _, blockers, _) = audit_state("meas-multi-graphic");
        assert!(
            verified,
            "multi-graphic float must bind primary graphic: {blockers:#?}"
        );
        write_file("paper/main.tex", tex_with_ext_fig.as_bytes());

        // Repo-root reports/figure_measurements.json is NOT a fallback path.
        fs::remove_file(canon.join("paper/reports/figure_measurements.json")).expect("remove");
        write_sidecar(
            "reports/figure_measurements.json",
            "paper/main.tex",
            finalize(base_row()),
        );
        let (verified, _, blockers, verdict) = audit_state("meas-root-path");
        assert!(!verified, "repo-root sidecar must be ignored");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");

        // source_pdf must be repo-root-relative, not main_dir-relative.
        let mut main_rel_source = base_row();
        main_rel_source["source_pdf"] = serde_json::json!("figs/result_curve.pdf");
        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            finalize(main_rel_source),
        );
        let (verified, _, blockers, _) = audit_state("meas-main-rel-source");
        assert!(!verified);
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));

        let mut bad_hash = base_row();
        bad_hash["source_pdf_sha256"] = serde_json::json!("0".repeat(64));
        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            finalize(bad_hash),
        );
        let (verified, _, blockers, _) = audit_state("meas-bad-hash");
        assert!(!verified);
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));

        let mut bad_checksum = base_row();
        bad_checksum["checksum_sha256"] = serde_json::json!("0".repeat(64));
        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            bad_checksum,
        );
        let (verified, _, _, _) = audit_state("meas-bad-checksum");
        assert!(!verified);

        write_sidecar(
            "paper/reports/figure_measurements.json",
            "other/main.tex",
            finalize(base_row()),
        );
        let (verified, _, _, _) = audit_state("meas-wrong-manuscript");
        assert!(!verified);

        let mut verdict_row = base_row();
        verdict_row["verdict"] = serde_json::json!("passed");
        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            finalize(verdict_row),
        );
        let (verified, _, _, _) = audit_state("meas-self-verdict");
        assert!(!verified);

        write_sidecar(
            "paper/reports/figure_measurements.json",
            "paper/main.tex",
            finalize(base_row()),
        );
        let mut mutated = fig_pdf.clone();
        mutated.extend_from_slice(b"\n% modified\n");
        write_file("paper/figs/result_curve.pdf", &mutated);
        let (verified, _, blockers, verdict) = audit_state("meas-stale-pdf");
        assert!(
            !verified,
            "mutated PDF must invalidate source_pdf_sha256 binding"
        );
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");
    }

    #[test]
    fn tofu_figure_audit_receipt_is_primary_and_fails_closed_on_mutation() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
        let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
            "\\section{Introduction}",
            "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
        );
        let write_file = |rel: &str, content: &[u8]| {
            let path = tmp.path().join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("mkdir");
            }
            fs::write(&path, content).expect("write");
        };
        write_file("paper/.tofu_paper_meta.json", meta.as_bytes());
        write_file("paper/main.tex", tex_with_ext_fig.as_bytes());
        write_file("paper/refs.bib", b"");
        write_file("paper/main.pdf", &sample_pdf_bytes(6));
        let fig_pdf = sample_pdf_bytes(1);
        write_file("paper/figs/result_curve.pdf", &fig_pdf);
        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let fig_sha = crate::figure_audit_receipt::sha256_file_hex(
            &canon.join("paper/figs/result_curve.pdf"),
        )
        .expect("figure sha");
        let audit_state = |id: &str| -> (bool, String, Vec<String>, String) {
            let overview = analyze_paper_project(&test_overview_input(id, &canon));
            let ms = overview
                .manuscripts
                .iter()
                .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
                .expect("manuscript");
            let fa = &ms.submission_readiness.figure_audit;
            (
                fa.verified,
                fa.status.clone(),
                fa.blocking_errors.clone(),
                ms.submission_readiness.verdict.clone(),
            )
        };
        let make_entry =
            |asset_rel_path: &str| crate::figure_audit_receipt::FigureAuditReceiptEntry {
                asset_rel_path: asset_rel_path.to_string(),
                asset_sha256: fig_sha.clone(),
                figure_label: Some("fig:result".to_string()),
                role: FigureRole::ResultChart,
                printed_width_mm: Some(82.0),
                native_width_pt: Some(240.0),
                native_height_pt: Some(150.0),
                box_count: None,
                concrete_examples: None,
                has_quantitative_values: Some(true),
                labels: vec!["Accuracy".to_string()],
                label_budget_chars: None,
                is_decorative_only: false,
                prose_chars: 88,
                caption_dependent: false,
                panel_width_fraction: 0.904,
                panel_gutter_cm: 0.353,
                panel_vertical_alignment: PanelAlignment::Center,
                font_size_pt: 7.5,
                palette: PalettePreset::Editorial,
                text_overlaps: 0,
                graphic_overlaps: 0,
                edge_clipped: false,
                t2i_assisted: false,
                measured_at_ms: 1_700_000_000_000,
            };

        // 1. No receipt/sidecar -> unverified red.
        let (verified, status, blockers, verdict) = audit_state("receipt-missing");
        assert!(!verified);
        assert_eq!(status, "unverified");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");

        // 2. Valid main_dir `.tofu/figure_audits.json` receipt -> verified green.
        crate::figure_audit_receipt::upsert_receipt_entry(
            &canon.join("paper"),
            make_entry("figs/result_curve.pdf"),
        )
        .expect("upsert paper receipt");
        let (verified, status, blockers, verdict) = audit_state("receipt-valid");
        assert!(verified, "{blockers:#?}");
        assert_eq!(status, "passed", "{blockers:#?}");
        assert!(!blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "green", "{blockers:#?}");

        // 3. Receipt fallback remains usable when an invalid sidecar is present.
        write_file(
            "paper/reports/figure_measurements.json",
            b"{\"schema\":\"tofu.paper.figure_measurements/v1\",\"manuscript\":\"paper/main.tex\",\"figures\":[]}",
        );
        let (verified, _, blockers, _) = audit_state("receipt-wins-over-bad-sidecar");
        assert!(verified, "{blockers:#?}");

        // 4. Valid root `.tofu/figure_audits.json` receipt (repo-relative key) also accepted.
        fs::remove_file(canon.join("paper/.tofu/figure_audits.json"))
            .expect("remove paper receipt");
        fs::remove_file(canon.join("paper/reports/figure_measurements.json"))
            .expect("remove sidecar");
        crate::figure_audit_receipt::upsert_receipt_entry(
            &canon,
            make_entry("paper/figs/result_curve.pdf"),
        )
        .expect("upsert root receipt");
        let (verified, status, blockers, _) = audit_state("receipt-root-valid");
        assert!(verified, "{blockers:#?}");
        assert_eq!(status, "passed", "{blockers:#?}");

        // 4b. B1 adversarial: label mismatch (with measured defects) fails closed.
        let mut other = make_entry("paper/figs/result_curve.pdf");
        other.figure_label = Some("fig:TOTALLY_OTHER".to_string());
        other.text_overlaps = 9;
        other.graphic_overlaps = 9;
        other.edge_clipped = true;
        other.t2i_assisted = true;
        crate::figure_audit_receipt::upsert_receipt_entry(&canon, other).expect("upsert root");
        let (verified, _, blockers, verdict) = audit_state("receipt-label-mismatch");
        assert!(!verified, "label mismatch must not verify");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");

        // 4c. Matching label but measured defects must produce blockers, never green.
        let mut defective = make_entry("paper/figs/result_curve.pdf");
        defective.text_overlaps = 9;
        defective.graphic_overlaps = 9;
        defective.edge_clipped = true;
        defective.t2i_assisted = true;
        crate::figure_audit_receipt::upsert_receipt_entry(&canon, defective).expect("upsert");
        let (_, status, blockers, verdict) = audit_state("receipt-defects");
        assert_eq!(status, "failed", "{blockers:#?}");
        assert_eq!(verdict, "red", "{blockers:#?}");
        for code in [
            "text_overlap",
            "graphic_overlap",
            "edge_clipped",
            "t2i_assisted",
        ] {
            assert!(
                blockers.iter().any(|e| e.contains(code)),
                "missing {code}: {blockers:#?}"
            );
        }

        // 4d. Strict receipt schema: unknown and missing fields fail closed.
        let write_store = |value: &Value| {
            let path = canon.join(".tofu/figure_audits.json");
            fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            fs::write(&path, serde_json::to_vec_pretty(value).expect("json")).expect("write");
        };
        let base_entry_value =
            serde_json::to_value(make_entry("paper/figs/result_curve.pdf")).expect("value");
        let mut unknown_field = serde_json::json!({
            "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
            "entries": {"paper/figs/result_curve.pdf": base_entry_value.clone()},
        });
        unknown_field["entries"]["paper/figs/result_curve.pdf"]["verdict"] =
            serde_json::json!("passed");
        write_store(&unknown_field);
        let (verified, _, _, _) = audit_state("receipt-unknown-field");
        assert!(!verified);
        let mut missing_field = serde_json::json!({
            "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
            "entries": {"paper/figs/result_curve.pdf": base_entry_value},
        });
        missing_field["entries"]["paper/figs/result_curve.pdf"]
            .as_object_mut()
            .expect("obj")
            .remove("edge_clipped");
        write_store(&missing_field);
        let (verified, _, _, _) = audit_state("receipt-missing-field");
        assert!(!verified);

        // 4e. Symlinked requested asset must fail closed even with matching bytes.
        crate::figure_audit_receipt::upsert_receipt_entry(
            &canon,
            make_entry("paper/figs/result_curve.pdf"),
        )
        .expect("upsert clean");
        let real_path = canon.join("paper/figs/result_curve.real.pdf");
        fs::rename(canon.join("paper/figs/result_curve.pdf"), &real_path).expect("rename");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_path, canon.join("paper/figs/result_curve.pdf"))
            .expect("symlink");
        let (verified, _, _, _) = audit_state("receipt-symlink-asset");
        assert!(!verified, "symlinked asset must not verify");
        fs::remove_file(canon.join("paper/figs/result_curve.pdf")).expect("remove link");
        fs::rename(&real_path, canon.join("paper/figs/result_curve.pdf")).expect("restore");

        // 4f. Partial multi-graphic float (one receipt for two graphics) fails closed.
        write_file("paper/figs/second.pdf", &sample_pdf_bytes(2));
        let multi_tex = tex_with_ext_fig.replace(
            "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}",
            "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\includegraphics[width=0.4\\linewidth]{figs/second.pdf}",
        );
        write_file("paper/main.tex", multi_tex.as_bytes());
        let (verified, _, _, _) = audit_state("receipt-partial-multi-graphic");
        assert!(!verified, "partial float receipts must fail closed");

        // 4f-2. Multi-graphic receipts merge every graphic: a defect on the
        // second (non-first) graphic must block all four measured defects.
        let second_sha =
            crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/second.pdf"))
                .expect("second sha");
        let make_entry_with = |asset_rel_path: &str, sha: &str| {
            let mut entry = make_entry(asset_rel_path);
            entry.asset_sha256 = sha.to_string();
            entry
        };
        let mut defective_second = make_entry_with("figs/second.pdf", &second_sha);
        defective_second.text_overlaps = 9;
        defective_second.graphic_overlaps = 9;
        defective_second.edge_clipped = true;
        defective_second.t2i_assisted = true;
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), defective_second)
            .expect("upsert second");
        let (_, status, blockers, verdict) = audit_state("receipt-multi-graphic-second-defect");
        assert_eq!(status, "failed", "{blockers:#?}");
        assert_eq!(verdict, "red", "{blockers:#?}");
        for code in [
            "text_overlap",
            "graphic_overlap",
            "edge_clipped",
            "t2i_assisted",
        ] {
            assert!(
                blockers.iter().any(|e| e.contains(code)),
                "missing {code}: {blockers:#?}"
            );
        }

        // 4f-3. Defect on the first graphic of a multi-graphic float is retained.
        let mut defective_first = make_entry("figs/result_curve.pdf");
        defective_first.text_overlaps = 9;
        defective_first.graphic_overlaps = 9;
        defective_first.edge_clipped = true;
        defective_first.t2i_assisted = true;
        crate::figure_audit_receipt::upsert_receipt_entry(
            &canon.join("paper"),
            make_entry_with("figs/second.pdf", &second_sha),
        )
        .expect("upsert clean second");
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), defective_first)
            .expect("upsert defective first");
        let (_, status, blockers, verdict) = audit_state("receipt-multi-graphic-first-defect");
        assert_eq!(status, "failed", "{blockers:#?}");
        assert_eq!(verdict, "red", "{blockers:#?}");
        for code in [
            "text_overlap",
            "graphic_overlap",
            "edge_clipped",
            "t2i_assisted",
        ] {
            assert!(
                blockers.iter().any(|e| e.contains(code)),
                "missing {code}: {blockers:#?}"
            );
        }

        // 4f-4. Role/palette disagreement across multi-graphic receipts fails closed.
        let mut palette_mismatch = make_entry_with("figs/second.pdf", &second_sha);
        palette_mismatch.palette = PalettePreset::Nature;
        crate::figure_audit_receipt::upsert_receipt_entry(
            &canon.join("paper"),
            make_entry_with("figs/result_curve.pdf", &fig_sha),
        )
        .expect("upsert clean first");
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), palette_mismatch)
            .expect("upsert palette mismatch");
        let (verified, _, blockers, _) = audit_state("receipt-multi-graphic-palette-mismatch");
        assert!(
            !verified,
            "palette mismatch must fail closed: {blockers:#?}"
        );
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));

        let mut role_mismatch = make_entry_with("figs/second.pdf", &second_sha);
        role_mismatch.role = FigureRole::MethodDiagram;
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), role_mismatch)
            .expect("upsert role mismatch");
        let (verified, _, blockers, _) = audit_state("receipt-multi-graphic-role-mismatch");
        assert!(!verified, "role mismatch must fail closed: {blockers:#?}");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));

        fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove paper store");
        write_file("paper/main.tex", tex_with_ext_fig.as_bytes());

        // 4g. main_dir store is consulted before repo-root store.
        let mut paper_defect = make_entry("figs/result_curve.pdf");
        paper_defect.text_overlaps = 9;
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), paper_defect)
            .expect("upsert paper");
        let (_, status, blockers, verdict) = audit_state("receipt-main-dir-order");
        assert_eq!(status, "failed", "{blockers:#?}");
        assert_eq!(verdict, "red");
        assert!(blockers.iter().any(|e| e.contains("text_overlap")));
        fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove paper store");
        let (verified, status, _, _) = audit_state("receipt-root-after-main");
        assert!(verified);
        assert_eq!(status, "passed");

        // 5. Mutating the PDF makes the receipt stale -> fail-closed unverified red.
        let mut mutated = fig_pdf.clone();
        mutated.extend_from_slice(b"\n% modified\n");
        write_file("paper/figs/result_curve.pdf", &mutated);
        let (verified, _, blockers, verdict) = audit_state("receipt-stale");
        assert!(!verified, "mutated PDF must invalidate the receipt");
        assert!(blockers
            .iter()
            .any(|e| e.contains("figure_quality_unverified")));
        assert_eq!(verdict, "red");
    }

    #[test]
    fn external_figure_audit_receipt_verifies_by_sha256_and_fails_closed_on_mutation() {
        let tmp = TempDir::new().expect("tempdir");
        let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
        let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
            "\\section{Introduction}",
            "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
        );
        write_paper_fixture(tmp.path(), "paper/.tofu_paper_meta.json", meta);
        write_paper_fixture(tmp.path(), "paper/main.tex", &tex_with_ext_fig);
        write_paper_fixture(tmp.path(), "paper/refs.bib", "");
        let main_pdf = sample_pdf_bytes(6);
        write_paper_fixture(tmp.path(), "paper/main.pdf", &main_pdf);
        let fig_pdf = sample_pdf_bytes(1);
        write_paper_fixture(tmp.path(), "paper/figs/result_curve.pdf", &fig_pdf);

        let canon = fs::canonicalize(tmp.path()).expect("canon");

        // 1. Without `.tofu/figure_audits.json`, external graphic is unverified -> fails closed.
        let before = analyze_paper_project(&test_overview_input("fig-unverified", &canon));
        let ms_before = before
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("manuscript");
        assert!(!ms_before.submission_readiness.figure_audit.verified);
        assert_eq!(ms_before.submission_readiness.verdict, "red");

        // 2. Write exact SHA-256-matched figure audit receipt + verified multi-model panel review.
        let fig_sha = crate::figure_audit_receipt::sha256_file_hex(
            &canon.join("paper/figs/result_curve.pdf"),
        )
        .expect("fig sha");
        let receipt = crate::figure_audit_receipt::FigureAuditReceiptEntry {
            asset_rel_path: "paper/figs/result_curve.pdf".to_string(),
            asset_sha256: fig_sha,
            figure_label: Some("fig:result".to_string()),
            role: tofu_research::research::figure_depth_audit::FigureRole::ResultChart,
            printed_width_mm: Some(82.0),
            native_width_pt: Some(240.0),
            native_height_pt: Some(150.0),
            box_count: None,
            concrete_examples: None,
            has_quantitative_values: Some(true),
            labels: vec![
                "Context Length".to_string(),
                "Accuracy".to_string(),
                "Ours".to_string(),
            ],
            label_budget_chars: Some(20),
            is_decorative_only: false,
            prose_chars: 0,
            caption_dependent: false,
            panel_width_fraction: 1.0,
            panel_gutter_cm: 0.4,
            panel_vertical_alignment:
                tofu_research::research::figure_depth_audit::PanelAlignment::Center,
            font_size_pt: 8.2,
            palette: tofu_research::research::figures::PalettePreset::Editorial,
            text_overlaps: 0,
            graphic_overlaps: 0,
            edge_clipped: false,
            t2i_assisted: false,
            measured_at_ms: 1_700_000_000_000,
        };
        crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), receipt)
            .expect("write receipt");

        let main_pdf_sha =
            crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/main.pdf"))
                .expect("main pdf sha");
        let dims = tofu_research::research::iteration::PanelDimensionScores {
            novelty_and_thesis: 8.0,
            literature_and_positioning: 7.5,
            technical_soundness: 8.0,
            experimental_rigor: 8.0,
            analysis_and_insight: 7.5,
            figures_and_visual_clarity: 8.0,
            writing_and_layout: 8.0,
        };
        let mk_rev = |id: &str, model: &str, family: &str, score: f64| {
            tofu_research::research::iteration::PanelReviewerVerdict {
                reviewer_id: id.to_string(),
                role: "pc_reviewer".to_string(),
                model_id: model.to_string(),
                creator_family: family.to_string(),
                provider_id: None,
                vision_inspected: true,
                venue_overall: score,
                confidence: 4.0,
                decision: "accept".to_string(),
                novelty_verdict: tofu_research::research::iteration::NoveltyVerdict::SolidAdvance,
                dimensions: dims.clone(),
                section_audits: BTreeMap::new(),
                strengths: vec!["Strong empirical scaling evidence".to_string()],
                fatal_flaws: Vec::new(),
                major_weaknesses: Vec::new(),
                minor_weaknesses: Vec::new(),
                missing_references: Vec::new(),
                recommended_action: Some(
                    tofu_research::research::iteration::IterationAction::AcceptReady,
                ),
                summary: "Clear CCF-A accept.".to_string(),
            }
        };
        let panel_receipt = tofu_research::research::iteration::evaluate_multi_model_panel(
            "ICML 2026",
            &main_pdf_sha,
            "paper/main.pdf",
            1_700_000_000_000,
            Some("muse-ember-1.1"),
            vec![
                mk_rev("r1", "deepseek-v4.1-flash", "deepseek", 7.5),
                mk_rev("r2", "gpt-5.4", "openai", 8.0),
            ],
            tofu_research::research::iteration::AreaChairSynthesis {
                model_id: "gemini-3.5-pro".to_string(),
                creator_family: "google".to_string(),
                decision: "accept".to_string(),
                venue_overall: 7.5,
                rationale: "Unanimous CCF-A acceptance.".to_string(),
                fatal_flaws: Vec::new(),
                revision_plan: Vec::new(),
                recommended_action: Some(
                    tofu_research::research::iteration::IterationAction::AcceptReady,
                ),
            },
            false,
        );
        write_paper_fixture(
            tmp.path(),
            "paper/.tofu/paper_panel_review.json",
            serde_json::to_string_pretty(&panel_receipt).unwrap(),
        );

        let after = analyze_paper_project(&test_overview_input("fig-verified", &canon));
        let ms_after = after
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("manuscript");
        assert!(
            ms_after.submission_readiness.figure_audit.verified,
            "{:#?}",
            ms_after.submission_readiness.figure_audit
        );
        let panel_summary = ms_after
            .submission_readiness
            .multi_model_panel
            .as_ref()
            .expect("multi_model_panel summary");
        assert_eq!(panel_summary["accepted_ccfa"], serde_json::json!(true));
        assert_eq!(
            panel_summary["unbiased_multi_model"],
            serde_json::json!(true)
        );
        assert_eq!(
            panel_summary["pdf_sha256"].as_str(),
            Some(main_pdf_sha.as_str())
        );
        assert_eq!(
            ms_after.submission_readiness.verdict, "green",
            "{:#?}",
            ms_after.submission_readiness
        );

        // 3. Mutate 1 byte of the external figure PDF -> SHA-256 mismatch -> fails closed!
        let mut mutated = fig_pdf.clone();
        mutated.extend_from_slice(b"\n% modified\n");
        write_paper_fixture(tmp.path(), "paper/figs/result_curve.pdf", &mutated);
        let stale = analyze_paper_project(&test_overview_input("fig-stale", &canon));
        let ms_stale = stale
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("manuscript");
        assert!(
            !ms_stale.submission_readiness.figure_audit.verified,
            "mutated external graphic must invalidate SHA-256 receipt"
        );
        assert_eq!(ms_stale.submission_readiness.verdict, "red");
    }

    #[test]
    fn root_failed_latex_log_never_poisons_unrelated_subdirectory_manuscript() {
        let tmp = TempDir::new().expect("tempdir");
        let acl_tex = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Active ACL Edition}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
        let icml_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Legacy Provisional ICML Draft}]\\section{Intro}Hi\\end{document}\n";
        let plain_tex = "\\documentclass[11pt]{article}\n\\title{Single Column Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";

        write_paper_fixture(tmp.path(), "paper3/acl2027/main.tex", acl_tex);
        write_paper_fixture(tmp.path(), "paper3/acl2027/main.pdf", sample_pdf_bytes(10));
        write_paper_fixture(tmp.path(), "paper3/main.tex", icml_tex);
        write_paper_fixture(tmp.path(), "c4l/paper/main.tex", plain_tex);
        write_paper_fixture(tmp.path(), "c4l/paper/main.pdf", sample_pdf_bytes(12));

        // Stray failed build log at repo root from running `pdflatex paper3/acl2027/main.tex`
        // from the repository root without acl.sty in TEXINPUTS.
        let poisoned_root_log = "\
This is pdfTeX, Version 3.141592653-2.6-1.40.25 (TeX Live 2023/Debian)\n\
entering extended mode\n\
**paper3/acl2027/main.tex\n\
(./paper3/acl2027/main.tex\n\
! LaTeX Error: File `acl.sty' not found.\n\
! Emergency stop.\n\
!  ==> Fatal error occurred, no output PDF file produced!\n";
        write_paper_fixture(tmp.path(), "main.log", poisoned_root_log);

        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let overview = analyze_paper_project(&test_overview_input("root-log-iso", &canon));

        let p3 = overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper3/main.tex"))
            .expect("paper3/main.tex");
        assert_ne!(
            p3.compile_status, "error",
            "unrelated root main.log must not mark paper3/main.tex as compile error: {:#?}",
            p3.check_health
        );
        assert!(
            !p3.check_health
                .issues
                .iter()
                .any(|i| i.message.contains("acl.sty")),
            "paper3/main.tex must not inherit acl.sty error from root main.log"
        );

        let c4l = overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("c4l/paper/main.tex"))
            .expect("c4l/paper/main.tex");
        assert_eq!(
            c4l.compile_status, "compiled",
            "c4l/paper/main.tex has its own PDF and must not be poisoned by root main.log: {:#?}",
            c4l.check_health
        );
        assert!(
            !c4l.check_health
                .issues
                .iter()
                .any(|i| i.message.contains("acl.sty")),
            "c4l/paper/main.tex must not inherit acl.sty error from root main.log"
        );
    }

    #[test]
    fn nested_tofu_generation_snapshots_are_skipped_even_when_git_tracked() {
        let tmp = TempDir::new().expect("tempdir");
        write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
        write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(8));
        write_paper_fixture(
            tmp.path(),
            "paper/.tofu/paper_generations/gen_1/main.tex",
            CLEAN_ICML_TEX.replace("Deterministic Submission Readiness", "Archived Gen 1 Title"),
        );
        write_paper_fixture(
            tmp.path(),
            "paper/.tofu/paper_generations/gen_2/allocation/main.tex",
            CLEAN_ICML_TEX.replace("Deterministic Submission Readiness", "Archived Gen 2 Title"),
        );

        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(tmp.path())
            .status()
            .expect("git init");
        assert!(init.success());
        let add = std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(tmp.path())
            .status()
            .expect("git add");
        assert!(add.success());

        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let overview = analyze_paper_project(&test_overview_input("nested-tofu-skip", &canon));
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from(["paper/main.tex"]),
            "tracked nested .tofu/paper_generations snapshots must never leak into manuscripts: {paths:?}"
        );
    }

    #[test]
    fn declared_entry_tex_and_supersedes_exclude_legacy_editions() {
        let tmp = TempDir::new().expect("tempdir");
        let acl_tex = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Parallel Width Is a Symptom: Upgraded ACL Edition}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
        let legacy_icml = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Dependency Structure: Legacy ICML Draft}]\\section{Intro}Hi\\end{document}\n";
        let c4l_active = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{When Does Delegation Credit Work?}]\\section{Intro}Hi\\end{document}\n";
        let c4l_legacy = "\\documentclass[11pt]{article}\n\\title{Paying for Delegation: Old Single Column Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
        let archived_tex = "\\documentclass{article}\n\\title{Explicitly Archived Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";

        write_paper_fixture(
            tmp.path(),
            "paper/acl2027/.tofu_paper_meta.json",
            r#"{"venue":"ACL 2027","stage":"submission","paper_type":"long","entry_tex":"main.tex","supersedes":["../main.tex","../../../../etc/passwd"]}"#,
        );
        write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", acl_tex);
        write_paper_fixture(tmp.path(), "paper/acl2027/main.pdf", sample_pdf_bytes(12));
        write_paper_fixture(tmp.path(), "paper/main.tex", legacy_icml);
        write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(40));

        write_paper_fixture(
            tmp.path(),
            "c4l/paper/.tofu_paper_meta.json",
            r#"{"venue":"ICML 2027","stage":"submission","paper_type":"long","entry_tex":"main_icml.tex"}"#,
        );
        write_paper_fixture(tmp.path(), "c4l/paper/main_icml.tex", c4l_active);
        write_paper_fixture(tmp.path(), "c4l/paper/main_icml.pdf", sample_pdf_bytes(10));
        write_paper_fixture(tmp.path(), "c4l/paper/main.tex", c4l_legacy);
        write_paper_fixture(tmp.path(), "c4l/paper/main.pdf", sample_pdf_bytes(21));

        write_paper_fixture(
            tmp.path(),
            "old_draft/.tofu_paper_meta.json",
            r#"{"status":"superseded","superseded_by":"paper/acl2027/main.tex"}"#,
        );
        write_paper_fixture(tmp.path(), "old_draft/main.tex", archived_tex);

        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let overview = analyze_paper_project(&test_overview_input("supersedes-auth", &canon));
        let paths: BTreeSet<&str> = overview
            .manuscripts
            .iter()
            .filter_map(|m| m.main_tex_path.as_deref())
            .collect();
        assert_eq!(
            paths,
            BTreeSet::from(["c4l/paper/main_icml.tex", "paper/acl2027/main.tex"]),
            "legacy/superseded editions must be excluded when active entry_tex/supersedes is declared: {paths:?}"
        );
        assert!(
            overview.excluded_aux_count >= 3,
            "expected >= 3 excluded legacy manuscripts, got {}",
            overview.excluded_aux_count
        );
    }

    fn set_fixture_mtime(path: &Path, secs: u64) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open fixture")
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
            .expect("set fixture mtime");
    }

    #[test]
    fn figure_only_mutation_marks_pdf_stale_and_records_asset_in_manifest() {
        let tmp = TempDir::new().expect("tempdir");
        write_paper_fixture(
            tmp.path(),
            "main.tex",
            "\\documentclass{article}\n\\title{Figure Stale Paper}\n\\begin{document}\n\\begin{figure}\n\\includegraphics{figures/plot.png}\n\\caption{Plot.}\n\\end{figure}\n\\end{document}\n",
        );
        write_paper_fixture(tmp.path(), "figures/plot.png", "old figure");
        write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(2));
        set_fixture_mtime(&tmp.path().join("main.tex"), 100);
        set_fixture_mtime(&tmp.path().join("figures/plot.png"), 100);
        set_fixture_mtime(&tmp.path().join("main.pdf"), 200);

        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let input = test_overview_input("figure-fresh", &canon);
        let (fresh, manifest) = analyze_paper_project_with_manifest(&input);
        assert!(!fresh.manuscripts[0].pdf_is_stale);
        assert!(
            manifest
                .watched_files
                .iter()
                .any(|(path, _)| { path.ends_with(Path::new("figures").join("plot.png")) }),
            "figure asset must be in the overview watch manifest"
        );

        write_paper_fixture(tmp.path(), "figures/plot.png", "new figure");
        set_fixture_mtime(&tmp.path().join("figures/plot.png"), 300);
        let (stale, _) = analyze_paper_project_with_manifest(&input);
        assert!(stale.manuscripts[0].pdf_is_stale);
        let summary = analyze_paper_project_summary(&input).expect("summary");
        assert!(summary.pdf_is_stale);
    }

    #[test]
    fn retained_build_selection_matches_between_overview_and_summary() {
        let tmp = TempDir::new().expect("tempdir");
        write_paper_fixture(
            tmp.path(),
            "main.tex",
            "\\documentclass{article}\n\\title{Retained Selection Paper}\n\\begin{document}Hi\\end{document}\n",
        );
        write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(2));
        set_fixture_mtime(&tmp.path().join("main.tex"), 100);
        set_fixture_mtime(&tmp.path().join("main.pdf"), 200);

        let canon = fs::canonicalize(tmp.path()).expect("canon");
        let url = format!(
            "/api/v4/paper/builds/{}/{}/artifacts/document.pdf",
            "a".repeat(64),
            "b".repeat(32)
        );
        let mut input = test_overview_input("retained-parity", &canon);
        input.retained_builds = vec![RetainedBuildHint {
            main_file: "main.tex".to_owned(),
            document_id: "a".repeat(64),
            build_id: "b".repeat(32),
            status: "success".to_owned(),
            pdf_url: Some(url.clone()),
            compiled_at_ms: Some(300_000),
            page_count: Some(2),
            error_messages: Vec::new(),
        }];

        let overview = analyze_paper_project(&input);
        let summary = analyze_paper_project_summary(&input).expect("summary");
        assert_eq!(
            overview.manuscripts[0].pdf_url.as_deref(),
            Some(url.as_str())
        );
        assert_eq!(summary.pdf_url.as_deref(), Some(url.as_str()));
        assert_eq!(overview.manuscripts[0].compiled_at_ms, Some(300_000));
        assert_eq!(summary.compiled_at_ms, Some(300_000));
        assert_eq!(
            serde_json::to_value(summarize_paper_project(&overview).expect("from full"))
                .expect("json"),
            serde_json::to_value(&summary).expect("summary json")
        );

        // Replacing the same-name workspace PDF after the retained build makes both
        // entry points select the newer workspace bytes.
        write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(4));
        set_fixture_mtime(&tmp.path().join("main.pdf"), 400);
        let overview = analyze_paper_project(&input);
        let summary = analyze_paper_project_summary(&input).expect("summary");
        let workspace_url = format!("{}main.pdf", input.asset_url_prefix);
        assert_eq!(
            overview.manuscripts[0].pdf_url.as_deref(),
            Some(workspace_url.as_str())
        );
        assert_eq!(summary.pdf_url.as_deref(), Some(workspace_url.as_str()));
        assert_eq!(summary.page_count, 4);
    }
}
