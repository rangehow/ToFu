//! Automatic paper-centric project detection, manuscript vitality parsing,
//! visual asset indexing, and deterministic 5-step "Fastest Path to Read"
//! guide synthesis.
//!
//! Pure Rust, read-only, symlink-refusing, zero `.unwrap()` in production code.
//! Reuses existing `tofu-paper` authorities (`tex_diagnostics`, `bib_citations`,
//! `pdf_text`, `review`) rather than duplicating parsers or rules.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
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
use crate::tex_diagnostics::{
    balanced_braces, check_wide_figure_pdf_heights, extract_latex_errors, iter_section_headings,
    overfull_boxes, pages_from_log_text, parse_synctex_struct, run_pure_source_checks,
    ParsedSyncTex,
};

/// Directories skipped during manuscript source discovery (matching
/// `paper/documents.rs` + common language build/env directories).
const SOURCE_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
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

/// Protocol limit shared with `packages/tofu-front-rs/host/src/routes/paper/synctex.rs`.
const MAX_SYNCTEX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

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
    pub compile_status: String,
    pub page_count: usize,
    pub main_tex_path: Option<String>,
    pub pdf_url: Option<String>,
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
pub struct PaperCheckHealth {
    pub review_score: Option<String>,
    pub review_venue: Option<String>,
    pub review_summary: Option<String>,
    pub open_blocker_count: usize,
    pub warning_count: usize,
    pub passed_checks: bool,
    pub issues: Vec<PaperCheckIssue>,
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

fn re_empty_math() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| compile_regex(r"\$[\s,.;:]*\$")).as_ref()
}

fn iter_latex_environments<'a>(text: &'a str, names: &[&str]) -> Vec<(&'a str, usize, &'a str)> {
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
            results.push((env_name, start, &text[body_start..body_end]));
            cursor = body_end + end_tag.len();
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

fn safe_read_file_inside(root: &Path, target: &Path) -> Option<Vec<u8>> {
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_target = fs::canonicalize(target).ok()?;
    if !canon_target.starts_with(&canon_root) {
        return None;
    }
    let rel = canon_target.strip_prefix(&canon_root).ok()?;
    let mut cursor = canon_root;
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cursor.push(seg);
            let meta = fs::symlink_metadata(&cursor).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
        }
    }
    let meta = fs::symlink_metadata(&canon_target).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    fs::read(&canon_target).ok()
}

fn safe_read_file_prefix_inside(root: &Path, target: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let canon_root = fs::canonicalize(root).ok()?;
    let canon_target = fs::canonicalize(target).ok()?;
    if !canon_target.starts_with(&canon_root) {
        return None;
    }
    let rel = canon_target.strip_prefix(&canon_root).ok()?;
    let mut cursor = canon_root;
    for comp in rel.components() {
        if let Component::Normal(seg) = comp {
            cursor.push(seg);
            let meta = fs::symlink_metadata(&cursor).ok()?;
            if meta.file_type().is_symlink() {
                return None;
            }
        }
    }
    let meta = fs::symlink_metadata(&canon_target).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    let file = fs::File::open(&canon_target).ok()?;
    let mut out = Vec::with_capacity((meta.len() as usize).min(max_bytes));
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
    ] {
        text = strip_command_with_braces(&text, cmd);
    }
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
    if let Some(re) = re_empty_math() {
        text = re.replace_all(&text, " ").into_owned();
    }
    collapse_whitespace(&text)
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
    let mut count = 0usize;
    let mut end_idx = cleaned.len();
    let chars: Vec<(usize, char)> = cleaned.char_indices().collect();
    for (pos, &(byte_idx, ch)) in chars.iter().enumerate() {
        let is_term = matches!(ch, '.' | '!' | '?' | '。' | '！' | '？');
        if !is_term {
            continue;
        }
        // Avoid breaking on abbreviations like "Fig." / "e.g." / decimal "3.14".
        let next_char = chars.get(pos + 1).map(|&(_, c)| c);
        if ch == '.' {
            if next_char.is_some_and(|c| !c.is_whitespace()) {
                continue;
            }
            let prefix = &cleaned[..byte_idx];
            let last_tok = prefix.split_whitespace().last().unwrap_or("");
            if matches!(
                last_tok.to_ascii_lowercase().as_str(),
                "fig" | "eq" | "tab" | "sec" | "al" | "e.g" | "i.e" | "vs" | "dr" | "prof"
            ) {
                continue;
            }
        }
        count += 1;
        if count >= max_sentences {
            end_idx = byte_idx + ch.len_utf8();
            break;
        }
    }
    cleaned[..end_idx].trim().to_owned()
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

fn is_safe_regular_file_under(root: &Path, path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.file_type().is_file() {
        return false;
    }
    let Ok(canon) = fs::canonicalize(path) else {
        return false;
    };
    canon.starts_with(root)
}

fn scan_tofu_review_receipts(root: &Path, review_files: &mut Vec<PathBuf>) {
    let tofu_dir = root.join(".tofu");
    let Ok(meta) = fs::symlink_metadata(&tofu_dir) else {
        return;
    };
    if !meta.file_type().is_dir() {
        return;
    }
    let mut stack = vec![tofu_dir];
    while let Some(dir) = stack.pop() {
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
    root: &Path,
    tex_files: &[PathBuf],
    pdf_files: &mut Vec<PathBuf>,
) {
    let mut base_dirs: HashSet<PathBuf> = HashSet::new();
    base_dirs.insert(root.to_path_buf());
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
                    if is_safe_regular_file_under(root, &path) && seen.insert(path.clone()) {
                        pdf_files.push(path);
                    }
                }
            }
        }
    }
}

fn collect_project_files_via_git(
    root: &Path,
) -> Option<(Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>)> {
    if !root.join(".git").exists() {
        return None;
    }
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
            "*.tex",
            "*.ltx",
            "*.bib",
            "*.pdf",
            "*paper_review*",
            "*paper_check*",
            "*review.md",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let mut tex_files = Vec::new();
    let mut bib_files = Vec::new();
    let mut pdf_files = Vec::new();
    let mut review_files = Vec::new();
    let mut seen = HashSet::new();

    for raw in output.stdout.split(|&b| b == 0) {
        if raw.is_empty() {
            continue;
        }
        let Ok(rel) = std::str::from_utf8(raw) else {
            continue;
        };
        if rel.starts_with(".tofu/") || is_source_skip_rel_path(rel) {
            continue;
        }
        let full = root.join(rel);
        if !seen.insert(full.clone()) || !is_safe_regular_file_under(root, &full) {
            continue;
        }
        classify_project_file(
            full,
            &mut tex_files,
            &mut bib_files,
            &mut pdf_files,
            &mut review_files,
        );
    }

    scan_gitignored_pdfs_in_build_dirs(root, &tex_files, &mut pdf_files);
    scan_tofu_review_receipts(root, &mut review_files);

    tex_files.sort();
    tex_files.dedup();
    bib_files.sort();
    bib_files.dedup();
    pdf_files.sort();
    pdf_files.dedup();
    review_files.sort();
    review_files.dedup();
    Some((tex_files, bib_files, pdf_files, review_files))
}

fn collect_project_files(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>, Vec<PathBuf>) {
    if let Some(git_files) = collect_project_files_via_git(root) {
        return git_files;
    }

    let mut tex_files = Vec::new();
    let mut bib_files = Vec::new();
    let mut pdf_files = Vec::new();
    let mut review_files = Vec::new();
    let mut stack = vec![root.to_path_buf()];

    while let Some(dir) = stack.pop() {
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
                // Never cross into nested independent Git repositories from a parent
                // workspace directory; each repo owns its own manuscripts.
                if path.join(".git").exists() {
                    continue;
                }
                stack.push(path);
            } else if ft.is_file() {
                classify_project_file(
                    path,
                    &mut tex_files,
                    &mut bib_files,
                    &mut pdf_files,
                    &mut review_files,
                );
            }
        }
    }

    scan_tofu_review_receipts(root, &mut review_files);

    tex_files.sort();
    tex_files.dedup();
    bib_files.sort();
    bib_files.dedup();
    pdf_files.sort();
    pdf_files.dedup();
    review_files.sort();
    review_files.dedup();
    (tex_files, bib_files, pdf_files, review_files)
}

fn resolve_tex_input_path(root: &Path, base_dir: &Path, raw_ref: &str) -> Option<PathBuf> {
    let trimmed = raw_ref.trim().trim_matches('"');
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains("..") {
        return None;
    }
    let candidates = if trimmed.to_ascii_lowercase().ends_with(".tex")
        || trimmed.to_ascii_lowercase().ends_with(".ltx")
    {
        vec![base_dir.join(trimmed), root.join(trimmed)]
    } else {
        vec![
            base_dir.join(format!("{trimmed}.tex")),
            base_dir.join(trimmed),
            root.join(format!("{trimmed}.tex")),
        ]
    };
    let canon_root = fs::canonicalize(root).ok()?;
    for cand in candidates {
        if let Ok(canon) = fs::canonicalize(&cand) {
            if canon.starts_with(&canon_root) && canon.is_file() {
                return Some(canon);
            }
        }
    }
    None
}

/// Expand the manuscript's `\input`/`\include`/`\subfile` tree in exact document
/// reading order, preserving `(rel_posix, raw_text, mtime_ms)` per file.
fn expand_manuscript_sources(root: &Path, main_file: &Path) -> Vec<(String, String, Option<i64>)> {
    let mut ordered = Vec::new();
    let mut visited = HashSet::new();
    let main_dir = main_file.parent().unwrap_or(root);

    fn walk(
        root: &Path,
        main_dir: &Path,
        current: &Path,
        visited: &mut HashSet<PathBuf>,
        ordered: &mut Vec<(String, String, Option<i64>)>,
    ) {
        let Ok(canon) = fs::canonicalize(current) else {
            return;
        };
        if !visited.insert(canon.clone()) {
            return;
        }
        let Some(bytes) = safe_read_file_inside(root, &canon) else {
            return;
        };
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let Some(rel) = path_to_posix(root, &canon) else {
            return;
        };
        let mtime = file_mtime_ms(&canon);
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
        let cur_dir = canon.parent().unwrap_or(main_dir);
        for child_ref in child_refs {
            let resolved = resolve_tex_input_path(root, cur_dir, &child_ref)
                .or_else(|| resolve_tex_input_path(root, main_dir, &child_ref));
            if let Some(child_path) = resolved {
                walk(root, main_dir, &child_path, visited, ordered);
            }
        }
    }

    walk(root, main_dir, main_file, &mut visited, &mut ordered);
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

fn resolve_graphic_asset(
    root: &Path,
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
    let canon_root = fs::canonicalize(root).ok()?;
    let mut search_bases: Vec<PathBuf> = vec![manuscript_dir.to_path_buf()];
    for gp in graphicspaths {
        search_bases.push(manuscript_dir.join(gp));
    }
    for sub in FIGURE_SUBDIRS {
        search_bases.push(manuscript_dir.join(sub));
    }
    if manuscript_dir != root {
        search_bases.push(root.to_path_buf());
    }

    let has_ext = Path::new(cleaned).extension().is_some();
    for base in search_bases {
        if has_ext {
            let cand = base.join(cleaned);
            if let Ok(canon) = fs::canonicalize(&cand) {
                if canon.starts_with(&canon_root) && canon.is_file() {
                    let rel = path_to_posix(&canon_root, &canon)?;
                    let ext = canon
                        .extension()
                        .and_then(|e| e.to_str())
                        .map(str::to_ascii_lowercase)
                        .unwrap_or_default();
                    let previewable = PREVIEWABLE_IMAGE_EXTS.contains(&ext.as_str());
                    return Some((rel, previewable));
                }
            }
        } else {
            for ext in GRAPHICS_SEARCH_EXTS {
                let cand = base.join(format!("{cleaned}.{ext}"));
                if let Ok(canon) = fs::canonicalize(&cand) {
                    if canon.starts_with(&canon_root) && canon.is_file() {
                        let rel = path_to_posix(&canon_root, &canon)?;
                        let previewable = PREVIEWABLE_IMAGE_EXTS.contains(ext);
                        return Some((rel, previewable));
                    }
                }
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
    let stem = main_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main");

    let mut pdf_path: Option<PathBuf> = None;
    let mut log_path: Option<PathBuf> = None;
    let mut synctex_path: Option<PathBuf> = None;

    let search_dirs: Vec<PathBuf> = BUILD_OUTPUT_SUBDIRS
        .iter()
        .flat_map(|sub| {
            let mut v = Vec::new();
            if sub.is_empty() {
                v.push(main_dir.to_path_buf());
                if main_dir != root {
                    v.push(root.to_path_buf());
                }
            } else {
                v.push(main_dir.join(sub));
                if main_dir != root {
                    v.push(root.join(sub));
                }
            }
            v
        })
        .collect();

    for dir in &search_dirs {
        if pdf_path.is_none() {
            let cand = dir.join(format!("{stem}.pdf"));
            if cand.is_file() {
                pdf_path = Some(cand);
            }
        }
        if log_path.is_none() {
            let cand = dir.join(format!("{stem}.log"));
            if cand.is_file() {
                log_path = Some(cand);
            }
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
        let headings = iter_section_headings(&stripped);
        let lines: Vec<&str> = raw.lines().collect();

        if headings.is_empty() {
            cumulative_words += count_words(&clean_latex_prose(&stripped));
            continue;
        }

        // Convert 1-based line numbers into line slices for body extraction.
        let mut prev_end_line = 0usize;
        for (idx, (line_no_i64, cmd, raw_title)) in headings.iter().enumerate() {
            let line_no = usize::try_from(*line_no_i64).unwrap_or(1).max(1);
            let start_idx = line_no.saturating_sub(1).min(lines.len());
            if start_idx > prev_end_line {
                let pre = lines[prev_end_line..start_idx].join("\n");
                cumulative_words += count_words(&clean_latex_prose(&pre));
            }
            let next_start_idx = headings
                .get(idx + 1)
                .map(|(n, _, _)| usize::try_from(*n).unwrap_or(lines.len()).saturating_sub(1))
                .unwrap_or(lines.len())
                .min(lines.len());
            let body_slice = if start_idx + 1 < next_start_idx {
                lines[start_idx + 1..next_start_idx].join("\n")
            } else {
                String::new()
            };
            let heading_window = lines[start_idx..(start_idx + 4).min(lines.len())].join("\n");
            let label = re_label_cmd()
                .and_then(|re| re.captures(&heading_window))
                .and_then(|c| c.get(1))
                .map(|m| m.as_str().trim().to_owned())
                .filter(|s| !s.is_empty());

            let clean_title = clean_latex_prose(raw_title);
            let clean_body = clean_latex_prose(&body_slice);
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
                level: section_level_from_cmd(cmd),
                title: clean_title,
                anchor,
                source_file: rel.clone(),
                line: line_no,
                body_prose: clean_body,
                word_offset: cumulative_words,
                word_count: wc,
            });
            cumulative_words += wc;
            prev_end_line = next_start_idx;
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

fn extract_figures_and_tables(
    root: &Path,
    manuscript_dir: &Path,
    sources: &[(String, String, Option<i64>)],
    sections: &[PaperSectionItem],
    graphicspaths: &[String],
    asset_url_prefix: &str,
    synctex: Option<&ParsedSyncTex>,
    total_pages: usize,
) -> Vec<PaperVisualAsset> {
    let mut visuals = Vec::new();
    let mut fig_idx = 0usize;
    let mut tab_idx = 0usize;
    let mut referenced_assets: HashSet<String> = HashSet::new();

    let float_envs = [
        "figure",
        "figure*",
        "wrapfigure",
        "table",
        "table*",
        "wraptable",
        "sidewaystable",
        "longtable",
    ];
    let total_files = sources.len().max(1);
    for (file_idx, (rel, raw, _)) in sources.iter().enumerate() {
        let stripped = strip_tex_comments(raw);
        let total_bytes = stripped.len().max(1);
        for (env_name, start_byte, body) in iter_latex_environments(&stripped, &float_envs) {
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
                            root,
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
    let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    for sub in FIGURE_SUBDIRS {
        let fig_dir = manuscript_dir.join(sub);
        let Ok(entries) = fs::read_dir(&fig_dir) else {
            continue;
        };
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
            let Ok(canon) = fs::canonicalize(&p) else {
                continue;
            };
            if !canon.starts_with(&canon_root) {
                continue;
            }
            let Some(rel) = path_to_posix(&canon_root, &canon) else {
                continue;
            };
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
    }

    visuals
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
                            if let Ok(canon) = fs::canonicalize(&cand) {
                                if canon.is_file() && seen_bibs.insert(canon.clone()) {
                                    declared_bibs.push(canon);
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
                if let Ok(canon) = fs::canonicalize(bib) {
                    if seen_bibs.insert(canon.clone()) {
                        declared_bibs.push(canon);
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

fn parse_review_receipts(
    root: &Path,
    review_files: &[PathBuf],
    cached_review: Option<&CachedReviewHint>,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Vec<PaperCheckIssue>,
) {
    let mut review_score: Option<String> = None;
    let mut review_venue: Option<String> = None;
    let mut review_summary: Option<String> = None;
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

    // 2. Merge optional cached Paper Mode peer review from storage.
    if let Some(cached) = cached_review {
        let extracted = extract_review_values(&cached.review_body, "");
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
        if review_venue.is_none() {
            review_venue = cached.venue.clone();
        }
        if review_summary.is_none() {
            review_summary = extracted
                .get("summary")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| first_sentences(s, 2));
        }
        if issues.is_empty() {
            if let Some(weaknesses) = extracted.get("weaknesses").and_then(Value::as_str) {
                for line in weaknesses.lines() {
                    let clean = line.trim().trim_start_matches(['-', '*', '•', ' ']).trim();
                    if clean.len() >= 12 {
                        issues.push(PaperCheckIssue {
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
        }
    }

    (review_score, review_venue, review_summary, issues)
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
}

fn capture_git_repo_snapshot(root: &Path) -> Option<GitRepoSnapshot> {
    if !root.join(".git").exists() {
        return None;
    }
    let mut changed = Vec::new();
    let mut seen_changed = HashSet::new();
    if let Ok(status_out) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
    {
        if status_out.status.success() {
            let text = String::from_utf8_lossy(&status_out.stdout);
            for line in text.lines() {
                if line.len() < 4 {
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
    if let Ok(log_out) = Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "log",
            "-n",
            "6",
            "--date=unix",
            "--name-only",
            "--pretty=format:COMMIT%x1f%h%x1f%ct%x1f%s",
        ])
        .output()
    {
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
            let window = &stripped[pos..stripped.len().min(pos + 6000)];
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
        for sentence in abstract_text.split(". ") {
            let clean = sentence.trim().trim_end_matches('.');
            if clean.len() >= 20 {
                bullets.push(format!("{clean}."));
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
    )
    .or_else(|| sections.iter().find(|s| s.level == 1 && s.index > 1));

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
        source_file: intro_sec
            .map(|s| s.source_file.clone())
            .unwrap_or_else(|| main_tex_rel.to_owned()),
        line: intro_sec.map(|s| s.line).or(Some(1)),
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
    let step5 = ReadingGuideStep {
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
    };

    vec![step1, step2, step3, step4, step5]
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

fn analyze_tex_manuscript(
    input: &PaperOverviewInput,
    root: &Path,
    main_file: &Path,
    all_bibs: &[PathBuf],
    all_pdfs: &[PathBuf],
    review_files: &[PathBuf],
    git_snapshot: Option<&GitRepoSnapshot>,
    include_recent_changes: bool,
) -> Option<PaperManuscriptOverview> {
    let main_rel = path_to_posix(root, main_file)?;
    let main_dir = main_file.parent().unwrap_or(root);
    let sources = expand_manuscript_sources(root, main_file);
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
    let (workspace_pdf, workspace_log, workspace_synctex) =
        find_compiled_artifacts(root, main_file, all_pdfs);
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
    let workspace_pdf_pages = workspace_pdf.as_deref().and_then(|p| {
        if let Some(pages) = known_pages_from_aux {
            return is_valid_pdf_header_inside(root, p).then_some(pages);
        }
        let bytes = safe_read_file_inside(root, p)?;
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
    });

    let newest_source_mtime = sources.iter().filter_map(|(_, _, m)| *m).max();

    // Decide authoritative PDF URL, compile status, timestamp, and page count.
    let (pdf_url, compile_status, compiled_at_ms, page_count) = match retained {
        Some(ret)
            if ret.status == "building" || ret.status == "running" || ret.status == "queued" =>
        {
            let fallback_url = ret.pdf_url.clone().or_else(|| {
                workspace_pdf_rel
                    .as_deref()
                    .map(|r| build_asset_url(&input.asset_url_prefix, r))
            });
            let pages = ret
                .page_count
                .or_else(|| {
                    synctex
                        .as_ref()
                        .and_then(|s| usize::try_from(s.max_page).ok())
                })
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
                let url = workspace_pdf_rel
                    .as_deref()
                    .map(|r| build_asset_url(&input.asset_url_prefix, r));
                let pages = synctex
                    .as_ref()
                    .and_then(|s| usize::try_from(s.max_page).ok())
                    .filter(|&p| p > 0)
                    .or_else(|| {
                        pages_from_log_text(log_text.as_deref())
                            .and_then(|n| usize::try_from(n).ok())
                    })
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
                    .or_else(|| {
                        synctex
                            .as_ref()
                            .and_then(|s| usize::try_from(s.max_page).ok())
                    })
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
                .as_deref()
                .filter(|_| workspace_pdf_pages.is_some())
                .map(|r| build_asset_url(&input.asset_url_prefix, r));
            (
                fallback_url,
                "error".to_owned(),
                ret.compiled_at_ms.or(workspace_pdf_mtime),
                workspace_pdf_pages.unwrap_or(0),
            )
        }
        _ => {
            if let (Some(rel), Some(pdf_pages)) = (&workspace_pdf_rel, workspace_pdf_pages) {
                let pages = synctex
                    .as_ref()
                    .and_then(|s| usize::try_from(s.max_page).ok())
                    .filter(|&p| p > 0)
                    .or_else(|| {
                        pages_from_log_text(log_text.as_deref())
                            .and_then(|n| usize::try_from(n).ok())
                    })
                    .unwrap_or(pdf_pages);
                let status = if !log_errors.is_empty() {
                    "error"
                } else {
                    "compiled"
                };
                (
                    Some(build_asset_url(&input.asset_url_prefix, rel)),
                    status.to_owned(),
                    workspace_pdf_mtime,
                    pages,
                )
            } else if !log_errors.is_empty() {
                (
                    None,
                    "error".to_owned(),
                    workspace_log.as_deref().and_then(file_mtime_ms),
                    0,
                )
            } else {
                (None, "source_only".to_owned(), None, 0)
            }
        }
    };

    let pdf_is_stale = match (newest_source_mtime, compiled_at_ms) {
        (Some(src_ms), Some(pdf_ms)) => src_ms > pdf_ms + 1_000,
        _ => false,
    };

    let (sections, body_word_count) =
        extract_sections_and_word_spans(&sources, synctex.as_ref(), page_count);
    let word_count = body_word_count.max(count_words(&clean_latex_prose(&combined_raw)));
    let graphicspaths = parse_graphicspaths(&sources);
    let figures = extract_figures_and_tables(
        root,
        main_dir,
        &sources,
        &sections,
        &graphicspaths,
        &input.asset_url_prefix,
        synctex.as_ref(),
        page_count,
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

    let (review_score, review_venue, review_summary, review_issues) =
        parse_review_receipts(root, review_files, input.cached_review.as_ref());
    issues.extend(review_issues);

    // Sort blockers (`error`) ahead of `warning` and `info`.
    issues.sort_by_key(|iss| match iss.severity.as_str() {
        "error" => 0u8,
        "warning" => 1u8,
        _ => 2u8,
    });

    let open_blocker_count = issues.iter().filter(|i| i.severity == "error").count();
    let warning_count = issues.iter().filter(|i| i.severity == "warning").count();
    let check_health = PaperCheckHealth {
        review_score,
        review_venue: review_venue.or_else(|| venue_hint.clone()),
        review_summary,
        open_blocker_count,
        warning_count,
        passed_checks: open_blocker_count == 0 && compile_status != "error",
        issues,
    };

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
            source_files.push(PaperSourceFileInfo {
                path: bib_rel.clone(),
                role: "bibliography".to_owned(),
                line_count: bib_text.lines().count(),
                word_count: 0,
                modified_at_ms: file_mtime_ms(&root.join(bib_rel)),
            });
        }
    }

    Some(PaperManuscriptOverview {
        id: stable_manuscript_id(&main_rel),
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
) -> Option<PaperManuscriptOverview> {
    let bytes = safe_read_file_inside(root, pdf_path)?;
    if !bytes.starts_with(b"%PDF-") {
        return None;
    }
    let rel = path_to_posix(root, pdf_path)?;
    let (pages, extracted_text) = extract_pdf_text(&bytes);
    let mtime = file_mtime_ms(pdf_path);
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

    let (review_score, review_venue, review_summary, review_issues) =
        parse_review_receipts(root, review_files, input.cached_review.as_ref());
    let open_blocker_count = review_issues
        .iter()
        .filter(|i| i.severity == "error")
        .count();
    let warning_count = review_issues
        .iter()
        .filter(|i| i.severity == "warning")
        .count();
    let check_health = PaperCheckHealth {
        review_score,
        review_venue,
        review_summary,
        open_blocker_count,
        warning_count,
        // A PDF and even a reviewer rating cannot establish source checks.
        passed_checks: false,
        issues: review_issues,
    };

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
            pages,
        )
    } else {
        Vec::new()
    };

    Some(PaperManuscriptOverview {
        id: stable_manuscript_id(&rel),
        title,
        authors: Vec::new(),
        venue_hint: None,
        abstract_text,
        main_tex_path: None,
        source_files: Vec::new(),
        pdf_url: Some(build_asset_url(&input.asset_url_prefix, &rel)),
        pdf_rel_path: Some(rel),
        compile_status: "compiled".to_owned(),
        compiled_at_ms: mtime,
        pdf_is_stale: false,
        page_count: pages,
        word_count,
        figure_count: 0,
        table_count: 0,
        citation_count: bib_entries,
        bib_entry_count: bib_entries,
        sections: Vec::new(),
        figures: Vec::new(),
        check_health,
        recent_changes,
        reading_guide,
    })
}

/// Automatically detect whether a project is paper-centric and extract its
/// complete showcase + 5-step Fast-Read Guide overview.
pub fn analyze_paper_project(input: &PaperOverviewInput) -> PaperProjectOverview {
    analyze_paper_project_inner(input, true)
}

/// Fast project summary scan for `/api/v4/paper/projects` that skips unused
/// per-project git-history (`git status` / `git log`) and reading-guide synthesis.
pub fn analyze_paper_project_summary(input: &PaperOverviewInput) -> Option<PaperProjectSummary> {
    let overview = analyze_paper_project_inner(input, false);
    summarize_paper_project(&overview)
}

fn analyze_paper_project_inner(
    input: &PaperOverviewInput,
    include_recent_changes: bool,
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

    let (tex_files, bib_files, pdf_files, review_files) = collect_project_files(&canon_root);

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
    }

    let mut raw_candidates: Vec<TexCandidate> = Vec::new();
    let mut excluded_aux_count: usize = 0;
    for tex in &tex_files {
        let Some(rel) = path_to_posix(&canon_root, tex) else {
            continue;
        };
        let Some(bytes) = safe_read_file_prefix_inside(&canon_root, tex, MAX_TEX_HEADER_BYTES)
        else {
            continue;
        };
        let header = String::from_utf8_lossy(&bytes);
        let Some(doc_class) = extract_documentclass(&header) else {
            continue;
        };
        let extracted_title = extract_manuscript_title(&header, None);
        if is_fixture_rel_path(&rel)
            || is_aux_manuscript_rel_path(&rel)
            || NON_MANUSCRIPT_DOC_CLASSES.contains(&doc_class.as_str())
            || is_bundled_template_tex(&rel, extracted_title.as_deref())
        {
            excluded_aux_count += 1;
            continue;
        }
        let retained_ok = input.retained_builds.iter().any(|b| {
            b.main_file == rel && matches!(b.status.as_str(), "success" | "building" | "running")
        });
        let (ws_pdf, _, _) = find_compiled_artifacts(&canon_root, tex, &pdf_files);
        let ws_mtime = ws_pdf.as_deref().and_then(file_mtime_ms).unwrap_or(0);
        let parent_rel = rel
            .rsplit_once('/')
            .map(|(dir, _)| dir.to_owned())
            .unwrap_or_default();
        let norm_title = extracted_title
            .as_deref()
            .map(normalize_title_key)
            .filter(|s| !s.is_empty());
        let venue_key = detect_venue_hint(&header).map(|v| v.to_ascii_lowercase());
        raw_candidates.push(TexCandidate {
            path: tex.clone(),
            is_copy_dir: is_copy_mirror_rel_path(&rel),
            rel,
            parent_rel,
            norm_title,
            venue_key,
            has_pdf: retained_ok || ws_pdf.is_some(),
            pdf_mtime_ms: ws_mtime,
        });
    }

    // Rank canonical manuscript paths ahead of mirrors, variant backups, and source-only copies.
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    struct CandidateRank<'a> {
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
    for cand in raw_candidates {
        let is_dup = if let Some(ref nt) = cand.norm_title {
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

    let main_tex_candidates: Vec<(PathBuf, String)> = kept_candidates
        .into_iter()
        .map(|c| (c.path, c.rel))
        .collect();

    let git_snapshot = if include_recent_changes
        && (!main_tex_candidates.is_empty()
            || !bib_files.is_empty()
            || !review_files.is_empty()
            || !input.retained_builds.is_empty())
    {
        capture_git_repo_snapshot(&canon_root)
    } else {
        None
    };

    let mut manuscripts: Vec<PaperManuscriptOverview> = Vec::new();
    for (main_path, _) in &main_tex_candidates {
        if let Some(ms) = analyze_tex_manuscript(
            input,
            &canon_root,
            main_path,
            &bib_files,
            &pdf_files,
            &review_files,
            git_snapshot.as_ref(),
            include_recent_changes,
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
            for pdf in candidate_pdfs.into_iter().take(3) {
                if let Some(ms) = analyze_pdf_only_manuscript(
                    input,
                    &canon_root,
                    &pdf,
                    &bib_files,
                    &review_files,
                    git_snapshot.as_ref(),
                    include_recent_changes,
                ) {
                    manuscripts.push(ms);
                }
            }
        }
    }

    // Prefer a compiled manuscript as primary when multiple manuscripts exist.
    manuscripts.sort_by_key(|m| {
        let status_rank = match m.compile_status.as_str() {
            "compiled" => 0u8,
            "building" => 1u8,
            "error" => 2u8,
            _ => 3u8,
        };
        (
            status_rank,
            std::cmp::Reverse(m.compiled_at_ms.unwrap_or(0)),
        )
    });

    let is_paper_project = !manuscripts.is_empty();
    let primary_manuscript_id = manuscripts.first().map(|m| m.id.clone());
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
        .map(|m| PaperBriefSummary {
            id: m.id.clone(),
            title: m.title.clone(),
            venue_hint: m.venue_hint.clone(),
            compile_status: m.compile_status.clone(),
            page_count: m.page_count,
            main_tex_path: m.main_tex_path.clone(),
            pdf_url: m.pdf_url.clone(),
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
        let theory = write(
            r"\section{Introduction} A conjecture.
\section{Theoretical Analysis} A proof.
\section{Conclusion} No experiments.
\section{Acknowledgments} We thank readers.",
        );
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
            "Gain and $9 10^4$"
        );
        assert!(!is_manuscript_relevant_path("paper3/acl2027/"));
        assert!(!is_manuscript_relevant_path("paper/main.log"));
        assert!(is_manuscript_relevant_path("paper/main.tex"));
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
}
