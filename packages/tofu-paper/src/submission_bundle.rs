//! Pure-Rust conference deadline (DDL) venue normalization and deterministic
//! submission artifact bundling (`paper.pdf`, clean `latex_source.zip`,
//! `.tofu/` audit receipts, `openreview_card.{json,md}`, `MANIFEST.json`, and
//! `CHECKLIST.md`).
//!
//! Zero `.unwrap()` in production code, symlink-refusing, read-only against
//! source project repositories, and backed by `tofu_research::zip_util`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::build_runner::read_regular_nofollow_bounded;
use crate::project_overview::PaperManuscriptOverview;
use tofu_research::zip_util::{build_deterministic_zip, ZipEntryOut};

pub const SUBMISSION_BUNDLE_SCHEMA: &str = "paper.submission_bundle.v1";

/// Maximum single PDF byte size admitted into a submission bundle (matching
/// `MAX_PDF_DOWNLOAD_BYTES` / archive bounds, never an arbitrary tuning knob).
const MAX_BUNDLE_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum single receipt / source text file size read into a bundle.
const MAX_RECEIPT_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Directories excluded when assembling a clean, reproducible `latex_source.zip`.
const LATEX_SOURCE_SKIP_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".tofu",
    "previews",
    "preview",
    "pages",
    "scripts",
    "data",
    "node_modules",
    "__pycache__",
    "venv",
    ".venv",
    "build",
    "_build",
    "out",
    "output",
    "outputs",
    "archive",
    "archives",
    "backup",
    "backups",
    "anonymous_submission",
    "anon_submission",
    "submission",
    "submissions",
    "tmp",
    "temp",
    "scratch",
    "target",
    "dist",
    "vendor",
    "vendors",
    "tests",
    "test",
    "__tests__",
];

/// Source/style extensions always included in a clean LaTeX source bundle.
const LATEX_CORE_EXTS: &[&str] = &[
    "tex", "ltx", "bib", "bbl", "sty", "cls", "bst", "def", "cfg", "clo", "ist", "dtx", "ins",
];

/// Figure/asset extensions included from clean figure/section subdirectories.
const LATEX_ASSET_EXTS: &[&str] = &["pdf", "png", "jpg", "jpeg", "eps", "svg"];

/// Subdirectory names that legitimately hold manuscript visual assets.
const LATEX_ASSET_DIRS: &[&str] = &[
    "figures", "figs", "fig", "images", "img", "assets", "plots", "diagrams", "tables", "sections",
    "appendix", "style", "styles",
];

/// Known `.tofu/` audit receipts snapshotted alongside each submission.
pub const AUDIT_RECEIPT_FILENAMES: &[&str] = &[
    "paper_panel_review.json",
    "paper_novelty_audit.json",
    "figure_audits.json",
    "blind_figure_audit.json",
    "peer_experiment_frontier.json",
    "issue_ledger.json",
    "paper_iteration_ledger.json",
    "paper_exemplar_dossier.json",
];

/// Normalized conference/venue descriptor used for deterministic smart DDL matching.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedVenue {
    pub family: String,
    pub year: Option<u32>,
    pub display: String,
    pub canonical_key: String,
}

const KNOWN_VENUE_FAMILIES: &[(&str, &str, &str)] = &[
    ("acl rolling review", "acl", "ACL"),
    ("acl-arr", "acl", "ACL"),
    ("acl_arr", "acl", "ACL"),
    ("neurips", "neurips", "NeurIPS"),
    ("nips", "neurips", "NeurIPS"),
    ("iclr", "iclr", "ICLR"),
    ("icml", "icml", "ICML"),
    ("emnlp", "emnlp", "EMNLP"),
    ("naacl", "naacl", "NAACL"),
    ("eacl", "eacl", "EACL"),
    ("aacl", "aacl", "AACL"),
    ("acl", "acl", "ACL"),
    ("arr", "acl", "ACL"),
    ("cvpr", "cvpr", "CVPR"),
    ("iccv", "iccv", "ICCV"),
    ("eccv", "eccv", "ECCV"),
    ("aaai", "aaai", "AAAI"),
    ("ijcai", "ijcai", "IJCAI"),
    ("kdd", "kdd", "KDD"),
    ("sigir", "sigir", "SIGIR"),
    ("www", "www", "WWW"),
    ("sigmod", "sigmod", "SIGMOD"),
    ("vldb", "vldb", "VLDB"),
    ("osdi", "osdi", "OSDI"),
    ("sosp", "sosp", "SOSP"),
    ("nsdi", "nsdi", "NSDI"),
    ("nlpcc", "nlpcc", "NLPCC"),
    ("colm", "colm", "COLM"),
    ("arxiv", "arxiv", "arXiv"),
];

/// Extract one conference year from a venue label or edition path.
///
/// Four-digit years (`ICML 2026`, `acl2027`) take precedence over two-digit
/// edition suffixes (`ICML'26`, `AAAI-27`, `icml26/`), which expand to
/// `2000 + n` and must still land in the supported 2020..=2099 window. Both
/// spellings normalize to the same four-digit year so panel receipts, campaign
/// matching, and overview venue gates agree.
pub(crate) fn extract_year_from_str(raw: &str) -> Option<u32> {
    let bytes = raw.as_bytes();
    if bytes.len() >= 4 {
        for i in 0..=bytes.len() - 4 {
            let slice = &bytes[i..i + 4];
            if !slice.iter().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let prev_is_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_is_digit = i + 4 < bytes.len() && bytes[i + 4].is_ascii_digit();
            if prev_is_digit || next_is_digit {
                continue;
            }
            if let Ok(text) = std::str::from_utf8(slice) {
                if let Ok(year) = text.parse::<u32>() {
                    if (2020..=2099).contains(&year) {
                        return Some(year);
                    }
                }
            }
        }
    }
    if bytes.len() < 2 {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    for i in 0..=bytes.len() - 2 {
        let slice = &bytes[i..i + 2];
        if !slice.iter().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let prev_is_digit = i > 0 && bytes[i - 1].is_ascii_digit();
        let next_is_digit = i + 2 < bytes.len() && bytes[i + 2].is_ascii_digit();
        let next_is_alpha = i + 2 < bytes.len() && bytes[i + 2].is_ascii_alphabetic();
        if prev_is_digit || next_is_digit || next_is_alpha {
            continue;
        }
        // Require explicit apostrophe (`'26` / `’26`) or a known venue token
        // immediately preceding the two-digit edition (`ICML26`, `AAAI-27`, `ACL 26`)
        // so unrelated numbers like `v25` or `exp_30` are never misparsed as years.
        let prefix = &lower[..i];
        let has_apostrophe_context =
            prefix.ends_with('\'') || prefix.ends_with('\u{2019}') || prefix.ends_with('`');
        let has_venue_context = if has_apostrophe_context {
            true
        } else {
            let trimmed_sep = prefix
                .strip_suffix([' ', '-', '_', '/', '.'])
                .unwrap_or(prefix);
            let token_start = trimmed_sep
                .rfind(|c: char| !c.is_ascii_alphabetic())
                .map(|idx| idx + 1)
                .unwrap_or(0);
            let token = &trimmed_sep[token_start..];
            !token.is_empty()
                && KNOWN_VENUE_FAMILIES
                    .iter()
                    .any(|&(needle, _, _)| needle == token)
        };
        if !has_venue_context {
            continue;
        }
        let Some(text) = std::str::from_utf8(slice).ok() else {
            continue;
        };
        let Ok(suffix) = text.parse::<u32>() else {
            continue;
        };
        let year = 2000 + suffix;
        if (2020..=2099).contains(&year) {
            return Some(year);
        }
    }
    None
}

fn contains_token_boundary(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(needle) {
        let abs = start + pos;
        let before_ok = abs == 0
            || !haystack[..abs]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphabetic());
        let end = abs + needle.len();
        let after_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic());
        if before_ok && after_ok {
            return true;
        }
        start = abs + needle.len();
    }
    false
}

/// Normalize a raw venue string (with an optional path hint such as
/// `paper/acl2027/main.tex` to fill in a missing conference year).
pub fn normalize_venue(raw: Option<&str>, path_hint: Option<&str>) -> Option<NormalizedVenue> {
    let trimmed = raw.map(str::trim).filter(|s| !s.is_empty());
    let path_trimmed = path_hint.map(str::trim).filter(|s| !s.is_empty());

    let primary_lower = trimmed.map(|s| s.to_ascii_lowercase());
    let path_lower = path_trimmed.map(|s| s.to_ascii_lowercase());

    let mut matched: Option<(&str, &str)> = None;
    if let Some(ref lower) = primary_lower {
        for &(needle, fam, label) in KNOWN_VENUE_FAMILIES {
            if contains_token_boundary(lower, needle) {
                matched = Some((fam, label));
                break;
            }
        }
    }
    if matched.is_none() {
        if let Some(ref pl) = path_lower {
            for &(needle, fam, label) in KNOWN_VENUE_FAMILIES {
                if contains_token_boundary(pl, needle) {
                    matched = Some((fam, label));
                    break;
                }
            }
        }
    }

    let year = trimmed
        .and_then(extract_year_from_str)
        .or_else(|| path_trimmed.and_then(extract_year_from_str));

    if let Some((family, label)) = matched {
        let display = match year {
            Some(y) => format!("{label} {y}"),
            None => label.to_owned(),
        };
        let canonical_key = match year {
            Some(y) => format!("{family}-{y}"),
            None => family.to_owned(),
        };
        return Some(NormalizedVenue {
            family: family.to_owned(),
            year,
            display,
            canonical_key,
        });
    }

    let raw_str = trimmed?;
    let slug = slugify_id(raw_str);
    if slug.is_empty() {
        return None;
    }
    let family = slug
        .split('-')
        .filter(|seg| !seg.chars().all(|c| c.is_ascii_digit()))
        .collect::<Vec<_>>()
        .join("-");
    let family = if family.is_empty() {
        slug.clone()
    } else {
        family
    };
    let canonical_key = match year {
        Some(y) if !family.contains(&y.to_string()) => format!("{family}-{y}"),
        _ => slug,
    };
    Some(NormalizedVenue {
        family,
        year,
        display: raw_str.to_owned(),
        canonical_key,
    })
}

/// Deterministic smart-collection match between one manuscript's venue/path and
/// a campaign's target venue plus optional aliases.
pub fn venue_matches_campaign(
    paper_venue: Option<&str>,
    paper_path_hint: Option<&str>,
    campaign_venue: &str,
    aliases: &[String],
) -> bool {
    let Some(paper_norm) = normalize_venue(paper_venue, paper_path_hint) else {
        return false;
    };
    let mut targets = Vec::with_capacity(1 + aliases.len());
    targets.push(campaign_venue);
    for a in aliases {
        let t = a.trim();
        if !t.is_empty() {
            targets.push(t);
        }
    }
    for target in targets {
        let Some(target_norm) = normalize_venue(Some(target), None) else {
            continue;
        };
        if paper_norm.family != target_norm.family {
            continue;
        }
        let year_ok = match (paper_norm.year, target_norm.year) {
            (Some(py), Some(ty)) => py == ty,
            _ => true,
        };
        if year_ok {
            return true;
        }
    }
    false
}

/// Map a normalized venue family to its corresponding policy ID in
/// `venue_submission_policies.json` when one exists.
pub fn submission_policy_venue_id(venue: &str) -> Option<&'static str> {
    let norm = normalize_venue(Some(venue), None)?;
    match (norm.family.as_str(), norm.year) {
        ("acl" | "emnlp" | "naacl" | "eacl" | "aacl", _) => Some("acl-arr"),
        ("iclr", Some(2027) | None) => Some("iclr-2027"),
        ("icml", Some(2027) | None) => Some("icml-2027"),
        _ => None,
    }
}

/// Convert arbitrary text into a safe ASCII filesystem/bundle slug.
pub fn slugify_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.len() <= 64 {
        trimmed.to_owned()
    } else {
        trimmed[..64].trim_end_matches('-').to_owned()
    }
}

fn sha256_hex_bytes(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Resolve a candidate path strictly inside `canon_root`, refusing symlinks on
/// every traversed component and ensuring the leaf is a regular file.
fn safe_read_regular_inside(
    canon_root: &Path,
    candidate: &Path,
    max_bytes: u64,
) -> Option<Vec<u8>> {
    let rel = candidate.strip_prefix(canon_root).ok()?;
    let mut cursor = canon_root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cursor.push(seg);
                let meta = fs::symlink_metadata(&cursor).ok()?;
                if meta.file_type().is_symlink() {
                    return None;
                }
            }
            Component::CurDir => {}
            _ => return None,
        }
    }
    let meta = fs::symlink_metadata(&cursor).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    read_regular_nofollow_bounded(&cursor, max_bytes).ok()
}

fn rel_posix(base: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(base).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_str()?.to_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(parts.join("/"))
}

/// Result of assembling a clean LaTeX source ZIP for one manuscript.
#[derive(Clone, Debug)]
pub struct CleanLatexSourceArchive {
    pub zip_bytes: Vec<u8>,
    pub sha256: String,
    pub included_files: Vec<String>,
}

/// Package a clean, reproducible `latex_source.zip` from `manuscript_dir`,
/// excluding build intermediates, `.tofu/`, previews, scripts, and the compiled
/// root manuscript PDF itself.
pub fn collect_clean_latex_source_zip(
    canon_project_root: &Path,
    manuscript_dir: &Path,
    main_tex_rel: Option<&str>,
    pdf_rel_path: Option<&str>,
) -> Result<CleanLatexSourceArchive, String> {
    if !manuscript_dir.starts_with(canon_project_root) {
        return Err("manuscript directory escapes project root".to_owned());
    }
    let main_tex_stem = main_tex_rel
        .and_then(|rel| Path::new(rel).file_stem().and_then(|s| s.to_str()))
        .map(|s| s.to_ascii_lowercase());
    let compiled_pdf_canon = pdf_rel_path.map(|rel| canon_project_root.join(rel));

    let mut collected: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut stack = vec![manuscript_dir.to_path_buf()];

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
                if name.starts_with('.') || LATEX_SOURCE_SKIP_DIRS.contains(&lower.as_str()) {
                    continue;
                }
                if fs::symlink_metadata(path.join(".git")).is_ok() {
                    continue;
                }
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if name.starts_with('.') {
                continue;
            }
            let Some(rel) = rel_posix(manuscript_dir, &path) else {
                continue;
            };
            if compiled_pdf_canon.as_ref().is_some_and(|pdf| *pdf == path) {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let stem_lower = path
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();

            let is_core = LATEX_CORE_EXTS.contains(&ext.as_str());
            let in_asset_subdir = rel
                .split('/')
                .rev()
                .skip(1)
                .any(|seg| LATEX_ASSET_DIRS.contains(&seg.to_ascii_lowercase().as_str()));
            let is_root_compiled_pdf = ext == "pdf"
                && !rel.contains('/')
                && (main_tex_stem.as_deref() == Some(stem_lower.as_str())
                    || stem_lower == "main"
                    || stem_lower == "paper"
                    || stem_lower == "manuscript");
            let is_clean_asset = LATEX_ASSET_EXTS.contains(&ext.as_str())
                && in_asset_subdir
                && !is_root_compiled_pdf;

            if !is_core && !is_clean_asset {
                continue;
            }
            let Some(bytes) =
                safe_read_regular_inside(canon_project_root, &path, MAX_BUNDLE_FILE_BYTES)
            else {
                continue;
            };
            collected.insert(rel, bytes);
        }
    }

    let included_files: Vec<String> = collected.keys().cloned().collect();
    let zip_entries: Vec<ZipEntryOut> = collected
        .into_iter()
        .map(|(name, data)| ZipEntryOut {
            name,
            data,
            compress_deflate: true,
            create_system: 3, // Unix
            external_attr: 0o100644 << 16,
        })
        .collect();
    let zip_bytes = build_deterministic_zip(&zip_entries).map_err(|err| err.to_string())?;
    let sha256 = sha256_hex_bytes(&zip_bytes);
    Ok(CleanLatexSourceArchive {
        zip_bytes,
        sha256,
        included_files,
    })
}

/// Collect available `.tofu/` audit receipts and `.tofu_paper_meta.json` for a manuscript.
pub fn collect_audit_receipts(
    canon_project_root: &Path,
    manuscript_dir: &Path,
) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let meta_path = manuscript_dir.join(".tofu_paper_meta.json");
    if let Some(bytes) =
        safe_read_regular_inside(canon_project_root, &meta_path, MAX_RECEIPT_FILE_BYTES)
    {
        out.insert("tofu_paper_meta.json".to_owned(), bytes);
    }
    let tofu_dir = manuscript_dir.join(".tofu");
    for &filename in AUDIT_RECEIPT_FILENAMES {
        let candidate = tofu_dir.join(filename);
        if let Some(bytes) =
            safe_read_regular_inside(canon_project_root, &candidate, MAX_RECEIPT_FILE_BYTES)
        {
            out.insert(filename.to_owned(), bytes);
        }
    }
    out
}

/// Input descriptor for one manuscript being collected into a submission bundle.
#[derive(Clone, Debug)]
pub struct BundlePaperInput {
    pub project_id: String,
    pub project_name: String,
    pub canon_project_root: PathBuf,
    pub lead_name: Option<String>,
    pub lead_conversation_id: Option<String>,
    pub submission_status: String,
    pub submission_note: Option<String>,
    pub manuscript: PaperManuscriptOverview,
}

#[derive(Clone, Debug)]
pub struct BundleOptions {
    pub bundle_name: String,
    pub campaign_id: Option<String>,
    pub campaign_title: Option<String>,
    pub venue: Option<String>,
    pub cycle: Option<String>,
    pub generated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundledPaperReceipt {
    pub order: usize,
    pub slot_dir: String,
    pub project_id: String,
    pub project_name: String,
    pub project_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_conversation_id: Option<String>,
    pub manuscript_id: String,
    pub title: String,
    pub authors: Vec<String>,
    pub venue: Option<String>,
    pub main_tex_path: Option<String>,
    pub compile_status: String,
    pub page_count: usize,
    pub pdf_is_stale: bool,
    pub pdf_included: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf_bytes: Option<usize>,
    pub latex_source_included: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latex_source_sha256: Option<String>,
    pub latex_source_file_count: usize,
    pub audit_receipt_files: Vec<String>,
    pub verdict: String,
    pub force_submit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub force_submit_reason: Option<String>,
    pub open_blocker_count: usize,
    pub warning_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_score: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_scale_max: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel_decision: Option<String>,
    pub submission_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submission_note: Option<String>,
    pub preflight_warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SubmissionBundleReceipt {
    pub schema: String,
    pub bundle_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub campaign_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub venue: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cycle: Option<String>,
    pub generated_at_ms: i64,
    pub paper_count: usize,
    pub ready_count: usize,
    pub warning_count: usize,
    pub missing_pdf_count: usize,
    pub total_bytes: usize,
    pub papers: Vec<BundledPaperReceipt>,
}

/// Materialized in-memory bundle files (relative POSIX paths under bundle root)
/// together with its structured receipt.
pub struct MaterializedSubmissionBundle {
    pub files: BTreeMap<String, Vec<u8>>,
    pub receipt: SubmissionBundleReceipt,
}

fn extract_panel_metrics(panel: Option<&Value>) -> (Option<f64>, Option<f64>, Option<String>) {
    let Some(obj) = panel.and_then(Value::as_object) else {
        return (None, None, None);
    };
    let score = obj
        .get("mean_venue_overall")
        .or_else(|| obj.get("ac_venue_overall"))
        .and_then(Value::as_f64);
    let scale = obj.get("scale_max").and_then(Value::as_f64);
    let decision = obj
        .get("consensus_decision")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (score, scale, decision)
}

fn render_openreview_card_md(paper: &BundlePaperInput, receipt: &BundledPaperReceipt) -> String {
    let mut lines = Vec::new();
    lines.push(format!("# {}", receipt.title));
    lines.push(String::new());
    if let Some(ref venue) = receipt.venue {
        lines.push(format!("- **Target Venue**: {venue}"));
    }
    if !receipt.authors.is_empty() {
        lines.push(format!("- **Authors**: {}", receipt.authors.join(", ")));
    }
    lines.push(format!(
        "- **Source Project**: `{}` ({})",
        receipt.project_name,
        receipt.lead_name.as_deref().unwrap_or("Workspace")
    ));
    if let Some(ref tex) = receipt.main_tex_path {
        lines.push(format!("- **Main TeX**: `{tex}`"));
    }
    lines.push(format!(
        "- **PDF**: {} ({} pages{})",
        if receipt.pdf_included {
            "paper.pdf"
        } else {
            "MISSING"
        },
        receipt.page_count,
        if receipt.pdf_is_stale { ", STALE" } else { "" }
    ));
    if let Some(ref sha) = receipt.pdf_sha256 {
        lines.push(format!("- **PDF SHA-256**: `{sha}`"));
    }
    lines.push(format!("- **Readiness Verdict**: `{}`", receipt.verdict));
    if let Some(score) = receipt.panel_score {
        let scale = receipt
            .panel_scale_max
            .map(|s| format!("/{s:.0}"))
            .unwrap_or_default();
        let dec = receipt
            .panel_decision
            .as_deref()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default();
        lines.push(format!("- **Multi-Model Panel**: {score:.2}{scale}{dec}"));
    }
    if receipt.force_submit {
        lines.push(format!(
            "- **Force-Submit Override**: YES — {}",
            receipt.force_submit_reason.as_deref().unwrap_or("")
        ));
    }
    if !receipt.preflight_warnings.is_empty() {
        lines.push(String::new());
        lines.push("## Preflight Warnings".to_owned());
        for w in &receipt.preflight_warnings {
            lines.push(format!("- {w}"));
        }
    }
    lines.push(String::new());
    lines.push("## Abstract (Copy-Paste Ready)".to_owned());
    lines.push(String::new());
    let abs = paper.manuscript.abstract_text.trim();
    if abs.is_empty() {
        lines.push("_(No abstract extracted from LaTeX source)_".to_owned());
    } else {
        lines.push(abs.to_owned());
    }
    lines.push(String::new());
    lines.join("\n")
}

fn render_checklist_md(receipt: &SubmissionBundleReceipt) -> String {
    let mut lines = Vec::new();
    let heading = receipt
        .campaign_title
        .as_deref()
        .or(receipt.venue.as_deref())
        .unwrap_or(&receipt.bundle_name);
    lines.push(format!("# Submission Bundle Checklist — {heading}"));
    lines.push(String::new());
    lines.push(format!(
        "- **Papers**: {} total · {} green/ready · {} with warnings · {} missing PDF",
        receipt.paper_count, receipt.ready_count, receipt.warning_count, receipt.missing_pdf_count
    ));
    if let Some(ref venue) = receipt.venue {
        lines.push(format!("- **Venue**: {venue}"));
    }
    if let Some(ref cycle) = receipt.cycle {
        lines.push(format!("- **Cycle**: {cycle}"));
    }
    lines.push(String::new());
    lines.push(
        "| # | Folder | Title | Project / Lead | Pages | Verdict | Panel | PDF | Source ZIP | Blockers |"
            .to_owned(),
    );
    lines.push("|---:|---|---|---|---:|---|---|---|---|---:|".to_owned());
    for p in &receipt.papers {
        let project_lead = match &p.lead_name {
            Some(lead) if lead != &p.project_name => format!("{} ({lead})", p.project_name),
            _ => p.project_name.clone(),
        };
        let panel = match p.panel_score {
            Some(s) => match p.panel_scale_max {
                Some(m) => format!("{s:.2}/{m:.0}"),
                None => format!("{s:.2}"),
            },
            None => "—".to_owned(),
        };
        let pdf_cell = if !p.pdf_included {
            "MISSING"
        } else if p.pdf_is_stale {
            "STALE"
        } else {
            "OK"
        };
        let src_cell = if p.latex_source_included {
            format!("{} files", p.latex_source_file_count)
        } else {
            "—".to_owned()
        };
        let verdict_cell = if p.force_submit {
            format!("{} (force)", p.verdict)
        } else {
            p.verdict.clone()
        };
        let safe_title = p.title.replace('|', "\\|");
        lines.push(format!(
            "| {} | `{}` | {} | {} | {} | {} | {} | {} | {} | {} |",
            p.order,
            p.slot_dir,
            safe_title,
            project_lead.replace('|', "\\|"),
            p.page_count,
            verdict_cell,
            panel,
            pdf_cell,
            src_cell,
            p.open_blocker_count
        ));
    }
    lines.push(String::new());
    let warned: Vec<&BundledPaperReceipt> = receipt
        .papers
        .iter()
        .filter(|p| !p.preflight_warnings.is_empty())
        .collect();
    if !warned.is_empty() {
        lines.push("## Attention Before Uploading".to_owned());
        lines.push(String::new());
        for p in warned {
            lines.push(format!("### {}. {}", p.order, p.title));
            for w in &p.preflight_warnings {
                lines.push(format!("- {w}"));
            }
            lines.push(String::new());
        }
    }
    lines.join("\n")
}

/// Build the full in-memory file map and structured receipt for one submission bundle.
pub fn materialize_submission_bundle(
    papers: &[BundlePaperInput],
    options: &BundleOptions,
) -> Result<MaterializedSubmissionBundle, String> {
    let bundle_name = {
        let s = slugify_id(&options.bundle_name);
        if s.is_empty() {
            "submission-bundle".to_owned()
        } else {
            s
        }
    };
    let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut paper_receipts: Vec<BundledPaperReceipt> = Vec::with_capacity(papers.len());
    let mut used_slots: BTreeSet<String> = BTreeSet::new();
    let mut ready_count = 0usize;
    let mut warning_count = 0usize;
    let mut missing_pdf_count = 0usize;

    for (idx, item) in papers.iter().enumerate() {
        let order = idx + 1;
        let ms = &item.manuscript;
        let base_slug = {
            let from_title = slugify_id(&ms.title);
            if !from_title.is_empty() {
                from_title
            } else {
                slugify_id(&item.project_name)
            }
        };
        let mut slot_dir = format!("{order:02}_{base_slug}");
        let mut dedup_idx = 2usize;
        while !used_slots.insert(slot_dir.clone()) {
            slot_dir = format!("{order:02}_{base_slug}_{dedup_idx}");
            dedup_idx += 1;
        }

        let manuscript_dir = ms
            .main_tex_path
            .as_deref()
            .and_then(|rel| {
                item.canon_project_root
                    .join(rel)
                    .parent()
                    .map(Path::to_path_buf)
            })
            .or_else(|| {
                ms.pdf_rel_path.as_deref().and_then(|rel| {
                    item.canon_project_root
                        .join(rel)
                        .parent()
                        .map(Path::to_path_buf)
                })
            })
            .unwrap_or_else(|| item.canon_project_root.clone());

        let mut preflight_warnings: Vec<String> = Vec::new();
        let mut pdf_included = false;
        let mut pdf_sha256: Option<String> = None;
        let mut pdf_bytes_len: Option<usize> = None;
        if let Some(ref pdf_rel) = ms.pdf_rel_path {
            let pdf_path = item.canon_project_root.join(pdf_rel);
            if let Some(bytes) =
                safe_read_regular_inside(&item.canon_project_root, &pdf_path, MAX_BUNDLE_FILE_BYTES)
            {
                if bytes.starts_with(b"%PDF-") {
                    pdf_sha256 = Some(sha256_hex_bytes(&bytes));
                    pdf_bytes_len = Some(bytes.len());
                    pdf_included = true;
                    files.insert(format!("{slot_dir}/paper.pdf"), bytes);
                } else {
                    preflight_warnings.push("Compiled PDF header is invalid".to_owned());
                }
            } else {
                preflight_warnings.push(format!("PDF missing or unreadable at `{pdf_rel}`"));
            }
        } else {
            preflight_warnings.push("No compiled PDF found for this manuscript".to_owned());
        }
        if !pdf_included {
            missing_pdf_count += 1;
        }
        if ms.pdf_is_stale {
            preflight_warnings.push(
                "LaTeX sources are newer than the compiled PDF (recompile before upload)"
                    .to_owned(),
            );
        }
        if ms.check_health.open_blocker_count > 0 {
            preflight_warnings.push(format!(
                "{} open blocker(s) reported by checks",
                ms.check_health.open_blocker_count
            ));
        }
        for gap in ms.submission_readiness.blocking_gaps.iter().take(6) {
            let trimmed = gap.trim();
            if !trimmed.is_empty() {
                preflight_warnings.push(trimmed.to_owned());
            }
        }

        let (latex_source_included, latex_source_sha256, latex_source_file_count) =
            if ms.main_tex_path.is_some() {
                match collect_clean_latex_source_zip(
                    &item.canon_project_root,
                    &manuscript_dir,
                    ms.main_tex_path.as_deref(),
                    ms.pdf_rel_path.as_deref(),
                ) {
                    Ok(archive) if !archive.included_files.is_empty() => {
                        let count = archive.included_files.len();
                        let sha = archive.sha256;
                        files.insert(format!("{slot_dir}/latex_source.zip"), archive.zip_bytes);
                        (true, Some(sha), count)
                    }
                    Ok(_) => (false, None, 0),
                    Err(err) => {
                        preflight_warnings.push(format!("LaTeX source bundle skipped: {err}"));
                        (false, None, 0)
                    }
                }
            } else {
                (false, None, 0)
            };

        let receipts = collect_audit_receipts(&item.canon_project_root, &manuscript_dir);
        let audit_receipt_files: Vec<String> = receipts.keys().cloned().collect();
        for (name, bytes) in receipts {
            files.insert(format!("{slot_dir}/audit_receipts/{name}"), bytes);
        }

        let (panel_score, panel_scale_max, panel_decision) =
            extract_panel_metrics(ms.submission_readiness.multi_model_panel.as_ref());
        let force_submit = ms
            .submission_readiness
            .user_override
            .as_ref()
            .is_some_and(|o| o.force_submit);
        let force_submit_reason = ms
            .submission_readiness
            .user_override
            .as_ref()
            .filter(|o| o.force_submit && !o.reason.trim().is_empty())
            .map(|o| o.reason.clone());
        let venue = ms
            .submission_readiness
            .venue
            .clone()
            .or_else(|| ms.venue_hint.clone());
        let verdict = if ms.submission_readiness.verdict.is_empty() {
            "unknown".to_owned()
        } else {
            ms.submission_readiness.verdict.clone()
        };
        if verdict == "green" && pdf_included && !ms.pdf_is_stale {
            ready_count += 1;
        }
        if !preflight_warnings.is_empty() {
            warning_count += 1;
        }

        let paper_receipt = BundledPaperReceipt {
            order,
            slot_dir: slot_dir.clone(),
            project_id: item.project_id.clone(),
            project_name: item.project_name.clone(),
            project_path: item.canon_project_root.to_string_lossy().into_owned(),
            lead_name: item.lead_name.clone(),
            lead_conversation_id: item.lead_conversation_id.clone(),
            manuscript_id: ms.id.clone(),
            title: ms.title.clone(),
            authors: ms.authors.clone(),
            venue,
            main_tex_path: ms.main_tex_path.clone(),
            compile_status: ms.compile_status.clone(),
            page_count: ms.page_count,
            pdf_is_stale: ms.pdf_is_stale,
            pdf_included,
            pdf_sha256,
            pdf_bytes: pdf_bytes_len,
            latex_source_included,
            latex_source_sha256,
            latex_source_file_count,
            audit_receipt_files,
            verdict,
            force_submit,
            force_submit_reason,
            open_blocker_count: ms.check_health.open_blocker_count,
            warning_count: ms.check_health.warning_count,
            panel_score,
            panel_scale_max,
            panel_decision,
            submission_status: item.submission_status.clone(),
            submission_note: item.submission_note.clone(),
            preflight_warnings,
        };

        let card_md = render_openreview_card_md(item, &paper_receipt);
        let card_json = serde_json::to_vec_pretty(&json!({
            "title": paper_receipt.title,
            "authors": paper_receipt.authors,
            "venue": paper_receipt.venue,
            "abstract": ms.abstract_text.trim(),
            "page_count": paper_receipt.page_count,
            "compile_status": paper_receipt.compile_status,
            "pdf_sha256": paper_receipt.pdf_sha256,
            "verdict": paper_receipt.verdict,
            "panel_score": paper_receipt.panel_score,
            "panel_scale_max": paper_receipt.panel_scale_max,
            "panel_decision": paper_receipt.panel_decision,
            "source_project": paper_receipt.project_name,
            "lead_name": paper_receipt.lead_name,
            "main_tex_path": paper_receipt.main_tex_path,
            "blocking_gaps": ms.submission_readiness.blocking_gaps,
            "preflight_warnings": paper_receipt.preflight_warnings,
        }))
        .map_err(|err| err.to_string())?;
        files.insert(
            format!("{slot_dir}/openreview_card.md"),
            card_md.into_bytes(),
        );
        files.insert(format!("{slot_dir}/openreview_card.json"), card_json);

        paper_receipts.push(paper_receipt);
    }

    let mut receipt = SubmissionBundleReceipt {
        schema: SUBMISSION_BUNDLE_SCHEMA.to_owned(),
        bundle_name,
        export_path: None,
        campaign_id: options.campaign_id.clone(),
        campaign_title: options.campaign_title.clone(),
        venue: options.venue.clone(),
        cycle: options.cycle.clone(),
        generated_at_ms: options.generated_at_ms,
        paper_count: paper_receipts.len(),
        ready_count,
        warning_count,
        missing_pdf_count,
        total_bytes: 0,
        papers: paper_receipts,
    };

    let checklist_md = render_checklist_md(&receipt);
    files.insert("CHECKLIST.md".to_owned(), checklist_md.into_bytes());
    let manifest_bytes = serde_json::to_vec_pretty(&receipt).map_err(|err| err.to_string())?;
    files.insert("MANIFEST.json".to_owned(), manifest_bytes);

    receipt.total_bytes = files.values().map(Vec::len).sum();
    // Re-serialize MANIFEST.json with the final byte total.
    let final_manifest = serde_json::to_vec_pretty(&receipt).map_err(|err| err.to_string())?;
    files.insert("MANIFEST.json".to_owned(), final_manifest);
    receipt.total_bytes = files.values().map(Vec::len).sum();

    Ok(MaterializedSubmissionBundle { files, receipt })
}

/// Pack a materialized bundle into one deterministic ZIP archive whose entries
/// live under `<bundle_name>/...`.
pub fn build_submission_bundle_zip(
    papers: &[BundlePaperInput],
    options: &BundleOptions,
) -> Result<(Vec<u8>, SubmissionBundleReceipt), String> {
    let materialized = materialize_submission_bundle(papers, options)?;
    let prefix = &materialized.receipt.bundle_name;
    let entries: Vec<ZipEntryOut> = materialized
        .files
        .into_iter()
        .map(|(rel, data)| {
            // PDFs and nested ZIPs are already compressed; storing avoids double CPU work.
            let compress_deflate = !rel.ends_with(".pdf") && !rel.ends_with(".zip");
            ZipEntryOut {
                name: format!("{prefix}/{rel}"),
                data,
                compress_deflate,
                create_system: 3,
                external_attr: 0o100644 << 16,
            }
        })
        .collect();
    let zip_bytes = build_deterministic_zip(&entries).map_err(|err| err.to_string())?;
    Ok((zip_bytes, materialized.receipt))
}

fn ensure_no_symlink_ancestors(path: &Path) -> Result<(), String> {
    let mut cursor = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                return Err("export directory must not contain `..` segments".to_owned());
            }
            Component::Prefix(p) => cursor.push(p.as_os_str()),
            Component::RootDir => cursor.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(seg) => {
                cursor.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&cursor) {
                    if meta.file_type().is_symlink() {
                        return Err(format!(
                            "export path contains symlink segment `{}`",
                            cursor.display()
                        ));
                    }
                    if !meta.file_type().is_dir() {
                        return Err(format!(
                            "export path segment `{}` is not a directory",
                            cursor.display()
                        ));
                    }
                }
            }
        }
    }
    Ok(())
}

/// Write a materialized bundle cleanly into `<export_root>/<bundle_name>/`
/// without mutating any source project repository.
pub fn export_submission_bundle_to_dir(
    papers: &[BundlePaperInput],
    options: &BundleOptions,
    export_root: &Path,
) -> Result<SubmissionBundleReceipt, String> {
    if !export_root.is_absolute() {
        return Err("export directory must be an absolute path".to_owned());
    }
    ensure_no_symlink_ancestors(export_root)?;
    fs::create_dir_all(export_root)
        .map_err(|err| format!("failed to create export root: {err}"))?;

    let mut materialized = materialize_submission_bundle(papers, options)?;
    let target_dir = export_root.join(&materialized.receipt.bundle_name);
    ensure_no_symlink_ancestors(&target_dir)?;

    let staging_name = format!(
        ".{}.staging-{}",
        materialized.receipt.bundle_name,
        uuid::Uuid::new_v4().simple()
    );
    let staging_dir = export_root.join(staging_name);
    fs::create_dir_all(&staging_dir)
        .map_err(|err| format!("failed to create staging dir: {err}"))?;

    let write_res = (|| -> Result<(), String> {
        for (rel, bytes) in &materialized.files {
            let dest = staging_dir.join(rel);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|err| err.to_string())?;
            }
            fs::write(&dest, bytes).map_err(|err| err.to_string())?;
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("failed to write submission bundle: {err}"));
    }

    if target_dir.exists() {
        let backup_name = format!(
            ".{}.prev-{}",
            materialized.receipt.bundle_name,
            uuid::Uuid::new_v4().simple()
        );
        let backup_dir = export_root.join(backup_name);
        fs::rename(&target_dir, &backup_dir).map_err(|err| {
            let _ = fs::remove_dir_all(&staging_dir);
            format!("failed to rotate previous export directory: {err}")
        })?;
        if let Err(err) = fs::rename(&staging_dir, &target_dir) {
            let _ = fs::rename(&backup_dir, &target_dir);
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(format!("failed to publish export directory: {err}"));
        }
        let _ = fs::remove_dir_all(&backup_dir);
    } else if let Err(err) = fs::rename(&staging_dir, &target_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(format!("failed to publish export directory: {err}"));
    }

    materialized.receipt.export_path = Some(target_dir.to_string_lossy().into_owned());
    Ok(materialized.receipt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project_overview::{analyze_paper_project, PaperOverviewInput};

    #[test]
    fn normalize_and_match_venues_accurately() {
        let acl27 = normalize_venue(Some("ACL 2027"), None).expect("acl27");
        assert_eq!(acl27.family, "acl");
        assert_eq!(acl27.year, Some(2027));
        assert_eq!(acl27.canonical_key, "acl-2027");
        assert_eq!(acl27.display, "ACL 2027");

        // Path hint supplies year when preamble only detects generic ACL.
        let from_path =
            normalize_venue(Some("ACL"), Some("paper/acl2027/main.tex")).expect("from path");
        assert_eq!(from_path.canonical_key, "acl-2027");

        assert!(venue_matches_campaign(
            Some("ACL 2027"),
            None,
            "acl-2027",
            &[]
        ));
        assert!(venue_matches_campaign(
            Some("ACL"),
            Some("paper/acl2027/main.tex"),
            "ACL 2027",
            &[]
        ));
        assert!(venue_matches_campaign(
            Some("ACL"),
            None,
            "ACL 2027",
            &["acl-arr".to_owned()]
        ));
        assert!(!venue_matches_campaign(
            Some("ICML 2027"),
            None,
            "ACL 2027",
            &[]
        ));
        assert!(!venue_matches_campaign(
            Some("ACL 2025"),
            None,
            "ACL 2027",
            &[]
        ));
        assert_eq!(submission_policy_venue_id("ACL 2027"), Some("acl-arr"));
        assert_eq!(submission_policy_venue_id("ICML 2027"), Some("icml-2027"));
    }

    #[test]
    fn two_digit_and_apostrophe_venue_years_normalize_to_four_digits() {
        let aaai27 = normalize_venue(Some("AAAI-27"), None).expect("aaai27");
        assert_eq!(aaai27.family, "aaai");
        assert_eq!(aaai27.year, Some(2027));
        assert_eq!(aaai27.display, "AAAI 2027");
        assert_eq!(aaai27.canonical_key, "aaai-2027");

        let icml26 = normalize_venue(Some("ICML'26"), None).expect("icml26");
        assert_eq!(icml26.family, "icml");
        assert_eq!(icml26.year, Some(2026));
        assert_eq!(icml26.display, "ICML 2026");
        assert_eq!(icml26.canonical_key, "icml-2026");

        // Curly apostrophe, hyphenated path edition, and attached suffix agree.
        for (raw, path, expected_year) in [
            ("ICML\u{2019}26", None, 2026),
            ("ICML", Some("paper/icml26/main.tex"), 2026),
            ("AAAI-27", Some("paper/aaai27/main.tex"), 2027),
            ("ICML26", None, 2026),
        ] {
            let norm = normalize_venue(Some(raw), path).expect("normalized");
            assert_eq!(norm.year, Some(expected_year), "{raw}");
        }

        // Four-digit and two-digit spellings match the same campaign.
        assert!(venue_matches_campaign(
            Some("ICML'26"),
            None,
            "ICML 2026",
            &[]
        ));
        assert!(venue_matches_campaign(
            Some("AAAI-27"),
            None,
            "AAAI 2027",
            &[]
        ));
        assert!(!venue_matches_campaign(
            Some("AAAI-27"),
            None,
            "AAAI 2026",
            &[]
        ));
    }

    #[test]
    fn clean_source_zip_and_bundle_export_exclude_intermediates() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let proj = tmp.path().join("acl2027-papers");
        let ms_dir = proj.join("acl3_tool_disclosure");
        fs::create_dir_all(ms_dir.join("figures")).expect("figs");
        fs::create_dir_all(ms_dir.join("sections")).expect("sections");
        fs::create_dir_all(ms_dir.join("previews")).expect("previews");
        fs::create_dir_all(ms_dir.join(".tofu")).expect(".tofu");

        fs::write(
            ms_dir.join(".tofu_paper_meta.json"),
            r#"{"venue":"ACL 2027","entry_tex":"main.tex","stage":"submission","paper_type":"long"}"#,
        )
        .expect("meta");
        fs::write(
            ms_dir.join("main.tex"),
            r#"\documentclass[11pt]{article}
\usepackage[review]{acl}
\title{Progressive Tool Disclosure for Agentic Models}
\author{Anonymous Authors}
\begin{document}
\maketitle
\begin{abstract}
We study progressive tool disclosure and measure token and accuracy tradeoffs.
\end{abstract}
\input{sections/intro}
\end{document}
"#,
        )
        .expect("tex");
        fs::write(
            ms_dir.join("sections/intro.tex"),
            "\\section{Introduction}\nHello.\n",
        )
        .expect("intro");
        fs::write(
            ms_dir.join("refs.bib"),
            "@article{a2026,title={A},author={B},year={2026}}\n",
        )
        .expect("bib");
        fs::write(ms_dir.join("acl.sty"), "% style\n").expect("sty");
        fs::write(ms_dir.join("figures/fig1.pdf"), b"%PDF-1.4\nfig1").expect("fig1");
        fs::write(ms_dir.join("main.pdf"), b"%PDF-1.4\ncompiled manuscript").expect("main.pdf");
        fs::write(ms_dir.join("main.aux"), "junk aux").expect("aux");
        fs::write(ms_dir.join("main.log"), "junk log").expect("log");
        fs::write(ms_dir.join("previews/page1.png"), b"png").expect("preview");
        fs::write(
            ms_dir.join(".tofu/paper_novelty_audit.json"),
            r#"{"ok":true,"status":"passed"}"#,
        )
        .expect("audit");

        let canon = fs::canonicalize(&proj).expect("canon");
        let ov = analyze_paper_project(&PaperOverviewInput {
            project_id: "proj-acl".to_owned(),
            project_path: canon.clone(),
            project_name: "acl2027-papers".to_owned(),
            asset_url_prefix: "/api/v4/paper/project-asset?project=proj-acl&file=".to_owned(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        });
        assert!(ov.is_paper_project);
        assert_eq!(ov.manuscripts.len(), 1);

        let input = BundlePaperInput {
            project_id: ov.project_id.clone(),
            project_name: ov.project_name.clone(),
            canon_project_root: canon.clone(),
            lead_name: Some("ACL Lead".to_owned()),
            lead_conversation_id: Some("coord-1".to_owned()),
            submission_status: "ready".to_owned(),
            submission_note: None,
            manuscript: ov.manuscripts[0].clone(),
        };
        let opts = BundleOptions {
            bundle_name: "acl-2027-submission".to_owned(),
            campaign_id: Some("camp-acl".to_owned()),
            campaign_title: Some("ACL 2027".to_owned()),
            venue: Some("ACL 2027".to_owned()),
            cycle: Some("2027-01".to_owned()),
            generated_at_ms: 1_700_000_000_000,
        };

        let (zip_bytes, receipt) =
            build_submission_bundle_zip(std::slice::from_ref(&input), &opts).expect("zip bundle");
        assert_eq!(receipt.paper_count, 1);
        assert_eq!(receipt.missing_pdf_count, 0);
        assert!(receipt.papers[0].pdf_included);
        assert!(receipt.papers[0].latex_source_included);
        assert!(receipt.papers[0]
            .audit_receipt_files
            .contains(&"paper_novelty_audit.json".to_owned()));

        let parsed = tofu_research::zip_util::read_zip_bytes(&zip_bytes).expect("parse outer zip");
        let names: BTreeSet<String> = parsed.entries.iter().map(|(k, _)| k.clone()).collect();
        assert!(names.contains("acl-2027-submission/MANIFEST.json"));
        assert!(names.contains("acl-2027-submission/CHECKLIST.md"));
        let slot = &receipt.papers[0].slot_dir;
        assert!(names.contains(&format!("acl-2027-submission/{slot}/paper.pdf")));
        assert!(names.contains(&format!("acl-2027-submission/{slot}/latex_source.zip")));
        assert!(names.contains(&format!("acl-2027-submission/{slot}/openreview_card.md")));
        assert!(names.contains(&format!("acl-2027-submission/{slot}/openreview_card.json")));
        assert!(names.contains(&format!(
            "acl-2027-submission/{slot}/audit_receipts/paper_novelty_audit.json"
        )));

        // Inspect inner latex_source.zip: clean sources kept, intermediates/previews excluded.
        let inner_bytes = parsed
            .entries
            .iter()
            .find(|(k, _)| k == &format!("acl-2027-submission/{slot}/latex_source.zip"))
            .map(|(_, v)| v.as_slice())
            .expect("inner zip");
        let inner = tofu_research::zip_util::read_zip_bytes(inner_bytes).expect("parse inner zip");
        let inner_names: BTreeSet<String> = inner.entries.iter().map(|(k, _)| k.clone()).collect();
        assert!(inner_names.contains("main.tex"));
        assert!(inner_names.contains("sections/intro.tex"));
        assert!(inner_names.contains("refs.bib"));
        assert!(inner_names.contains("acl.sty"));
        assert!(inner_names.contains("figures/fig1.pdf"));
        assert!(!inner_names.contains("main.pdf"));
        assert!(!inner_names.contains("main.aux"));
        assert!(!inner_names.contains("main.log"));
        assert!(!inner_names.contains("previews/page1.png"));

        // Export to local directory cleanly.
        let export_root = tmp.path().join("exports");
        let dir_receipt =
            export_submission_bundle_to_dir(&[input], &opts, &export_root).expect("dir export");
        assert!(export_root
            .join("acl-2027-submission/MANIFEST.json")
            .is_file());
        assert!(export_root
            .join(format!("acl-2027-submission/{slot}/paper.pdf"))
            .is_file());
        assert_eq!(
            dir_receipt.export_path.as_deref(),
            Some(
                export_root
                    .join("acl-2027-submission")
                    .to_string_lossy()
                    .as_ref()
            )
        );
    }

    #[test]
    fn two_digit_numbers_without_venue_or_apostrophe_context_are_not_misparsed_as_years() {
        for raw in [
            "paper/v25/main.tex",
            "exp_30/main.tex",
            "runs/run-26/main.tex",
            "draft 24",
            "26",
        ] {
            assert_eq!(
                extract_year_from_str(raw),
                None,
                "standalone 2-digit number in {raw:?} must not be parsed as a year"
            );
        }
        assert_eq!(extract_year_from_str("ICML'26"), Some(2026));
        assert_eq!(extract_year_from_str("ICML\u{2019}26"), Some(2026));
        assert_eq!(extract_year_from_str("AAAI-27"), Some(2027));
        assert_eq!(extract_year_from_str("paper/icml26/main.tex"), Some(2026));
        assert_eq!(extract_year_from_str("paper/acl_26/main.tex"), Some(2026));
        assert_eq!(
            extract_year_from_str("paper/v25/acl2027/main.tex"),
            Some(2027)
        );
        let norm = normalize_venue(Some("ICML"), Some("paper/v25/main.tex")).expect("norm");
        assert_eq!(norm.year, None);
    }
}
