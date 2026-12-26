//! Unbiased multi-model CCF-A panel review (`paper_panel_review`) and live
//! multi-source literature-survey & adversarial novelty prosecution (`paper_novelty_audit`).
//!
//! Reuses ToFu's single-authority `StorageProviderResolver`, `ResilientStreamingProvider`,
//! `tofu_research::research::iteration`, `tofu_paper::novelty_engine`, and `web::http_fetch`
//! so every interactive agent turn and autonomous pipeline job shares one unbiased,
//! venue-calibrated CCF-A acceptance gate and non-linear iteration / restart-from-scratch engine.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tofu_paper::bib_citations;
use tofu_paper::figure_audit_receipt::{self, sha256_file_hex};
use tofu_paper::figure_visual_audit_receipt;
use tofu_paper::novelty_engine;
use tofu_paper::pdf_layout_physics;
use tofu_paper::tex_diagnostics;
use tofu_research::research::discovery_lit;
use tofu_research::research::document as research_doc;
use tofu_research::research::exemplar_study;
use tofu_research::research::figure_depth_audit::{self, FigureAuditInput};
use tofu_research::research::iteration::{
    self, AreaChairSynthesis, GenerationPostMortem, IssueResolutionVerdict, IterationAction,
    IterationLedger, MultiModelPanelReceipt, NoveltyVerdict, PanelDimensionScores,
    PanelReviewerVerdict, PaperIssueLedger, PaperIssueStatus, RevisionPlanItem, RollbackStage,
    SectionAuditScore, ITERATION_LEDGER_SCHEMA, NOVELTY_AUDIT_SCHEMA,
};
use tofu_research::research::metric_reconcile;
use tofu_research::research::paper_depth;
use tofu_research::research::pre_writing_gate;
use tofu_research::research::proof_audit;
use tofu_research::research::venue as research_venue;
use tofu_storage_client::StorageV2Client;

use crate::engine::cancel::CancelToken;
use crate::engine::oauth::OAuthTokenManager;
use crate::engine::ports::ProviderRequest;
use crate::engine::provider_routing::{
    CachedModelRoutingStore, ModelRoutingStore, ResolvedProviderRoute, SecretKeySource,
    StorageProviderResolver,
};
use crate::engine::provider_wire::{
    model_supports_vision, HttpStreamingTransport, ProviderCircuitBreaker,
    ResilientStreamingProvider, RetryBackoffConfig, WireEndpointTarget,
};
use crate::engine::serve::research_document::parse_json_resilient;
use crate::engine::types::{Message, MessageImage, ProviderOutcome, Role};

use super::fs_ops::resolve_confined_path;
use super::media_inspect::load_sheet_as_verified_image;
use super::paper_studio::{
    assemble_expanded_tex, build_figure_grounded_excerpt, compose_pages_contact_sheet_numbered,
    extract_main_body_graphic_paths, load_paper_source_blobs, render_pdf_pages,
    run_paper_subprocess,
};
use super::web::WebToolConfig;

const PANEL_REVIEW_MAX_TOKENS: u64 = 16_384;
const PANEL_SAC_MAX_TOKENS: u64 = 16_384;
const NOVELTY_PROSECUTOR_MAX_TOKENS: u64 = 6_144;
// Full 8-page CCF-A bodies + 8-page Appendices routinely span 90-140k chars;
// keeping 160k chars (~40k tokens) ensures reviewers and SAC inspect Appendix
// proofs and per-family / bootstrap tables without mid-appendix truncation.
const MAX_MANUSCRIPT_PROMPT_CHARS: usize = 160_000;
const MAX_VISION_FIGURE_IMAGES: usize = 8;
const MAX_MAIN_BODY_VISION_PAGES: usize = 9;

/// Extract up to `MAX_VISION_FIGURE_IMAGES` distinct graphic asset paths referenced
/// via `\includegraphics` in `main_tex` and its `\input`/`\include` sections.
fn extract_included_figure_paths(project_dir: &Path, main_tex: &Path) -> Vec<PathBuf> {
    let mut texts = Vec::new();
    if let Ok(main_src) = std::fs::read_to_string(main_tex) {
        let input_re =
            regex::Regex::new(r"\\(?:input|include)\s*\{([^}]+)\}").expect("input regex");
        for cap in input_re.captures_iter(&main_src) {
            let raw = cap[1].trim();
            if raw.is_empty() || raw.contains("..") || raw.starts_with('/') {
                continue;
            }
            let cand = if raw.ends_with(".tex") {
                project_dir.join(raw)
            } else {
                project_dir.join(format!("{raw}.tex"))
            };
            if let Ok(sub) = std::fs::read_to_string(&cand) {
                texts.push(sub);
            }
        }
        texts.insert(0, main_src);
    }
    let inc_re =
        regex::Regex::new(r"\\includegraphics(?:\[[^\]]*\])?\s*\{([^}]+)\}").expect("inc regex");
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for src in texts {
        for line in src.lines() {
            let active = line.split('%').next().unwrap_or("");
            for cap in inc_re.captures_iter(active) {
                let raw = cap[1].trim();
                if raw.is_empty() || raw.contains("..") || raw.starts_with('/') {
                    continue;
                }
                let candidates = [
                    project_dir.join(raw),
                    project_dir.join(format!("{raw}.pdf")),
                    project_dir.join(format!("{raw}.png")),
                ];
                if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
                    if seen.insert(found.clone()) {
                        out.push(found);
                        if out.len() >= MAX_VISION_FIGURE_IMAGES {
                            return out;
                        }
                    }
                }
            }
        }
    }
    out
}

pub(super) struct ManuscriptVisionBundle {
    pub(super) images: Vec<MessageImage>,
    pub(super) image_paths: Vec<PathBuf>,
    pub(super) page_sheets_attached: usize,
    _tmp_dir: Option<tempfile::TempDir>,
}

/// Auto-render crisp 4-page-per-sheet contact sheets covering ALL main-body pages
/// (pages 1..=min(total, 9)) plus up to 8 referenced main-body figures at 160 DPI so
/// vision-capable HTTP AND local_cli panel reviewers and the Area Chair inspect EVERY
/// page's layout, tables, spacing, and real figure pixels — never blind to images.
fn collect_manuscript_vision_images(
    project_dir: &Path,
    main_tex: &Path,
    pdf: &Path,
) -> ManuscriptVisionBundle {
    let mut images: Vec<MessageImage> = Vec::new();
    let mut image_paths: Vec<PathBuf> = Vec::new();
    let mut page_sheets_attached = 0usize;
    let Ok(tmp_dir) = tempfile::Builder::new()
        .prefix("tofu-panel-vision-")
        .tempdir()
    else {
        return ManuscriptVisionBundle {
            images,
            image_paths,
            page_sheets_attached,
            _tmp_dir: None,
        };
    };

    // 1. Render ALL main-body pages (up to 9 pages) into crisp 2x2 contact sheets (<=4 pages/sheet)
    // so reviewers can actually read Tables, Figures, Abstract overflow, and Conclusion layout on
    // Pages 1..9 rather than inspecting only Page 1 or a blurry 12-up thumbnail sheet.
    let pages_dir = tmp_dir.path().join("pages");
    let rendered_pages = render_pdf_pages(pdf, &pages_dir, 130);
    if !rendered_pages.is_empty() {
        let main_pages: Vec<(usize, PathBuf)> = rendered_pages
            .into_iter()
            .take(MAX_MAIN_BODY_VISION_PAGES)
            .enumerate()
            .map(|(i, p)| (i + 1, p))
            .collect();
        for (sheet_idx, chunk) in main_pages.chunks(4).enumerate() {
            let sheet_path = tmp_dir
                .path()
                .join(format!("pages_sheet_{}.jpg", sheet_idx + 1));
            if let Some(written) = compose_pages_contact_sheet_numbered(chunk, &sheet_path) {
                if let Some(img) = load_sheet_as_verified_image(&written) {
                    images.push(img);
                    image_paths.push(written);
                    page_sheets_attached += 1;
                }
            }
        }
    }
    if page_sheets_attached == 0 {
        // Fallback to any existing previews/pages_sheet.* if pdftoppm failed.
        for cand in [
            project_dir.join("previews/pages_sheet.jpg"),
            project_dir.join("previews/pages_sheet.png"),
        ] {
            if cand.is_file() {
                if let Some(img) = load_sheet_as_verified_image(&cand) {
                    images.push(img);
                    image_paths.push(cand);
                    page_sheets_attached += 1;
                    break;
                }
            }
        }
    }

    // 2. Render up to 8 referenced main-body figures at 160 DPI so every figure is visually audited.
    for (idx, fig_path) in extract_included_figure_paths(project_dir, main_tex)
        .into_iter()
        .enumerate()
    {
        let ext = fig_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if ext == "pdf" {
            let stem = tmp_dir.path().join(format!("fig_{idx}"));
            let mut cmd = std::process::Command::new("pdftoppm");
            cmd.args(["-png", "-r", "160", "-f", "1", "-l", "1", "-singlefile"])
                .arg(&fig_path)
                .arg(&stem);
            if let Ok(out) = run_paper_subprocess(
                &mut cmd,
                std::time::Duration::from_secs(20),
                256 * 1024,
                "pdftoppm-panel-fig",
            ) {
                let png = stem.with_extension("png");
                if out.status.success() && png.is_file() {
                    if let Some(img) = load_sheet_as_verified_image(&png) {
                        images.push(img);
                        image_paths.push(png);
                    }
                }
            }
        } else if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp") {
            if let Some(img) = load_sheet_as_verified_image(&fig_path) {
                images.push(img);
                image_paths.push(fig_path);
            }
        }
    }
    ManuscriptVisionBundle {
        images,
        image_paths,
        page_sheets_attached,
        _tmp_dir: Some(tmp_dir),
    }
}

/// Extract `.tex` source files from a gzipped arXiv e-print archive (POSIX tar.gz or single gzipped `.tex`)
/// in pure safe Rust without shelling out or introducing external tar dependencies.
fn extract_tex_from_arxiv_eprint_bytes(raw_bytes: &[u8]) -> Option<String> {
    const MAX_DECOMPRESSED_BYTES: usize = 8 * 1024 * 1024;
    let decoded: Vec<u8> = if raw_bytes.len() >= 2 && raw_bytes[0] == 0x1f && raw_bytes[1] == 0x8b {
        let gz = flate2::read::GzDecoder::new(raw_bytes);
        let mut buf = Vec::new();
        gz.take(MAX_DECOMPRESSED_BYTES as u64)
            .read_to_end(&mut buf)
            .ok()?;
        buf
    } else {
        raw_bytes
            .iter()
            .copied()
            .take(MAX_DECOMPRESSED_BYTES)
            .collect()
    };

    // Check if the payload is a POSIX tar archive (`ustar` at offset 257 or valid octal size header).
    let is_tar = decoded.len() >= 1024
        && (decoded.get(257..262) == Some(b"ustar")
            || decoded
                .get(124..135)
                .and_then(|s| std::str::from_utf8(s).ok())
                .is_some_and(|s| {
                    let t = s.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
                    !t.is_empty() && u64::from_str_radix(t, 8).is_ok()
                }));
    if !is_tar {
        let txt = String::from_utf8_lossy(&decoded).into_owned();
        return txt.contains("\\begin{document}").then_some(txt);
    }

    let mut tex_files: BTreeMap<String, String> = BTreeMap::new();
    let mut off = 0usize;
    while off + 512 <= decoded.len() {
        let hdr = &decoded[off..off + 512];
        if hdr.iter().all(|&b| b == 0) {
            break;
        }
        let name_end = hdr[..100].iter().position(|&b| b == 0).unwrap_or(100);
        let name = String::from_utf8_lossy(&hdr[..name_end])
            .trim()
            .trim_start_matches("./")
            .to_string();
        let size_str = String::from_utf8_lossy(&hdr[124..136]);
        let size_clean = size_str.trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
        let Ok(size) = usize::from_str_radix(size_clean, 8) else {
            break;
        };
        let typeflag = hdr[156];
        let data_start = off + 512;
        let data_end = data_start.saturating_add(size).min(decoded.len());
        let padded = size.div_ceil(512) * 512;
        off = data_start.saturating_add(padded);
        if (typeflag == 0 || typeflag == b'0')
            && name.to_ascii_lowercase().ends_with(".tex")
            && data_end <= decoded.len()
        {
            tex_files.insert(
                name,
                String::from_utf8_lossy(&decoded[data_start..data_end]).into_owned(),
            );
        }
    }
    if tex_files.is_empty() {
        return None;
    }
    // Locate root `.tex` containing `\begin{document}` and inline `\input`/`\include` targets.
    let (root_name, root_src) = tex_files
        .iter()
        .filter(|(_, src)| src.contains("\\begin{document}"))
        .max_by_key(|(name, src)| {
            let bonus = if name.eq_ignore_ascii_case("main.tex") {
                100_000
            } else {
                0
            };
            bonus + src.len()
        })
        .map(|(k, v)| (k.clone(), v.clone()))?;

    fn expand_mem(
        files: &BTreeMap<String, String>,
        cur_name: &str,
        src: &str,
        depth: usize,
    ) -> String {
        if depth > 5 {
            return src.to_string();
        }
        static RE_INP: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
        let re_inp = RE_INP.get_or_init(|| {
            regex::Regex::new(r"\\(?:input|include)\s*\{([^}]+)\}").expect("mem input regex")
        });
        let cur_dir = cur_name.rsplit_once('/').map(|(d, _)| d).unwrap_or("");
        let mut out = String::with_capacity(src.len());
        for line in src.lines() {
            let active = line.split('%').next().unwrap_or("");
            if re_inp.is_match(active) {
                let replaced = re_inp.replace_all(active, |caps: &regex::Captures<'_>| {
                    let raw = caps[1].trim().trim_start_matches("./");
                    let with_ext = if raw.ends_with(".tex") {
                        raw.to_string()
                    } else {
                        format!("{raw}.tex")
                    };
                    let prefixed = if cur_dir.is_empty() {
                        with_ext.clone()
                    } else {
                        format!("{cur_dir}/{with_ext}")
                    };
                    if let Some(sub) = files.get(&prefixed).or_else(|| files.get(&with_ext)) {
                        expand_mem(files, &with_ext, sub, depth + 1)
                    } else {
                        caps[0].to_string()
                    }
                });
                out.push_str(&replaced);
            } else {
                out.push_str(active);
            }
            out.push('\n');
        }
        out
    }

    Some(expand_mem(&tex_files, &root_name, &root_src, 0))
}

/// Fetch and empirically measure up to 3 live arXiv `.tex` sources via ToFu's single network authority.
fn fetch_live_arxiv_exemplar_studies(
    web_cfg: &WebToolConfig,
    cancel: &CancelToken,
    title: &str,
    explicit_ids: &[String],
    limit: usize,
) -> Vec<Value> {
    let mut ids: Vec<(String, String)> = explicit_ids
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .map(|id| (id, String::new()))
        .collect();
    if ids.is_empty() && !title.trim().is_empty() {
        for rec in fetch_arxiv_neighbors(web_cfg, cancel, title, limit.saturating_mul(2).max(4)) {
            if let Some(aid) = rec["arxiv_id"].as_str().filter(|s| !s.is_empty()) {
                ids.push((
                    aid.to_string(),
                    rec["title"].as_str().unwrap_or("").to_string(),
                ));
            }
        }
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for (aid, found_title) in ids {
        if out.len() >= limit {
            break;
        }
        if !seen.insert(aid.clone()) {
            continue;
        }
        let url = format!("https://arxiv.org/e-print/{aid}");
        let Ok(bytes) = super::paper_domain::http_get_bytes(&url, 12 * 1024 * 1024) else {
            continue;
        };
        let Some(expanded_tex) = extract_tex_from_arxiv_eprint_bytes(&bytes) else {
            continue;
        };
        let (tex_title, _) = extract_tex_title_and_abstract(&expanded_tex);
        let metrics = exemplar_study::analyze_tex_craft_metrics(&expanded_tex);
        out.push(json!({
            "arxiv_id": aid,
            "title": if !tex_title.is_empty() { tex_title } else { found_title },
            "source_url": url,
            "craft_metrics": metrics,
        }));
    }
    out
}

pub struct PaperPanelContext<'a> {
    pub(crate) visual_memo: Option<&'a super::paper_reuse::VisualMemo>,
    pub workspace: &'a Path,
    pub owner_user_id: u64,
    pub tenant_id: &'a str,
    pub conversation_id: &'a str,
    pub storage_client: Option<&'a Arc<StorageV2Client>>,
    pub data_root: Option<&'a Path>,
    pub oauth_manager: Option<&'a Arc<OAuthTokenManager>>,
    pub circuit_breaker: Option<&'a Arc<ProviderCircuitBreaker>>,
    pub current_model: Option<&'a str>,
    pub web_config: &'a WebToolConfig,
    pub cancel: &'a CancelToken,
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn rel_display(workspace: &Path, path: &Path) -> String {
    path.strip_prefix(workspace)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

pub(super) fn parse_excluded_model_set(args: &Value) -> HashSet<String> {
    let mut set = HashSet::new();
    for item in parse_string_vec(args.get("exclude_models")) {
        let low = item.trim().to_ascii_lowercase();
        if !low.is_empty() {
            set.insert(low);
        }
    }
    if let Some(single) = args
        .get("exclude_model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        set.insert(single.to_ascii_lowercase());
    }
    set
}

pub(super) fn parse_requested_models_with_single(args: &Value) -> Vec<String> {
    let mut out = parse_string_vec(args.get("models"));
    if let Some(single) = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !out.iter().any(|m| m.eq_ignore_ascii_case(single)) {
            out.push(single.to_string());
        }
    }
    out
}

pub(super) fn model_is_excluded(model_id: &str, excluded: &HashSet<String>) -> bool {
    if excluded.is_empty() {
        return false;
    }
    let low = model_id.trim().to_ascii_lowercase();
    excluded.contains(&low)
        || excluded
            .iter()
            .any(|ex| low.ends_with(&format!("/{ex}")) || ex.ends_with(&format!("/{low}")))
}

pub(super) fn parse_explicit_ac_model(args: &Value) -> Option<String> {
    args.get("ac_model")
        .or_else(|| args.get("chair_model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(super) fn build_resolver(
    ctx: &PaperPanelContext<'_>,
) -> Result<StorageProviderResolver<Arc<CachedModelRoutingStore<Arc<StorageV2Client>>>>, String> {
    let client = ctx.storage_client.ok_or_else(|| {
        "multi-model paper review requires storage-backed model routing".to_string()
    })?;
    let data_root = ctx.data_root.ok_or_else(|| {
        "multi-model paper review requires data_root for model routing".to_string()
    })?;
    let config_dir = if data_root.join("config").is_dir() {
        data_root.join("config")
    } else {
        data_root.to_path_buf()
    };
    let store = Arc::new(CachedModelRoutingStore::new(Arc::clone(client)));
    let mut resolver = StorageProviderResolver::new(store, SecretKeySource::ConfigDir(config_dir))
        .with_aa_cache_root(data_root.to_path_buf());
    if let Some(oauth) = ctx.oauth_manager {
        resolver = resolver.with_oauth_manager(Arc::clone(oauth));
    }
    Ok(resolver)
}

#[derive(Debug, Clone)]
pub(super) struct LocalCliCandidate {
    pub(super) model_id: String,
    pub(super) wire_model_id: String,
    pub(super) creator_family: String,
    pub(super) provider_id: String,
    pub(super) driver: String,
    pub(super) subscription: String,
}

/// Discover authorized, enabled `local_cli:*` (`local_cli:antigravity`, `local_cli:opencode`)
/// panel candidates directly from ToFu's model-routing authority document for resilient cross-runtime
/// failover when native HTTP API channels are quota-exhausted.
pub(super) fn discover_local_cli_panel_candidates(
    ctx: &PaperPanelContext<'_>,
    exclude_model_id: Option<&str>,
    requested_models: &[String],
    limit: usize,
) -> Vec<LocalCliCandidate> {
    let Some(client) = ctx.storage_client else {
        return Vec::new();
    };
    if ctx.owner_user_id == 0 || limit == 0 {
        return Vec::new();
    }
    let store = CachedModelRoutingStore::new(Arc::clone(client));
    let Ok(Some(row)) = store.get_authority(ctx.owner_user_id, ctx.tenant_id) else {
        return Vec::new();
    };
    let Some(doc) = row.get("document").and_then(Value::as_object) else {
        return Vec::new();
    };

    let pa_by_id: HashMap<&str, &Value> = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.get("provider_access_id")
                .and_then(Value::as_str)
                .map(|k| (k, v))
        })
        .collect();
    let conn_by_id: HashMap<&str, &Value> = doc
        .get("connections")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            v.get("connection_id")
                .and_then(Value::as_str)
                .map(|k| (k, v))
        })
        .collect();
    let off_by_id: HashMap<&str, &Value> = doc
        .get("offerings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.get("offering_id").and_then(Value::as_str).map(|k| (k, v)))
        .collect();
    let model_by_key: HashMap<(&str, &str), &Value> = doc
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let cid = v.get("creator_id").and_then(Value::as_str)?;
            let mid = v.get("model_id").and_then(Value::as_str)?;
            Some(((cid, mid), v))
        })
        .collect();

    let excl = exclude_model_id.map(|s| s.trim().to_ascii_lowercase());
    let req_set: HashSet<String> = requested_models
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let now_secs = now_millis() as f64 / 1000.0;
    let aa_snapshot = ctx.data_root.and_then(|root| {
        tofu_model_routing::capability_rank::load_cached_aa_snapshot(root, now_secs)
    });

    struct ScoredCliCandidate {
        cand: LocalCliCandidate,
        entry: tofu_model_routing::capability_rank::CapabilityEntry,
        is_auto_admitted: bool,
        is_speed_premium: u8,
        priority: u64,
    }

    let mut raw: Vec<ScoredCliCandidate> = Vec::new();
    let mut seen_models: HashSet<String> = HashSet::new();
    for dep in doc
        .get("deployments")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(conn_id) = dep.get("connection_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(off_id) = dep.get("offering_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(conn) = conn_by_id.get(conn_id) else {
            continue;
        };
        let Some(off) = off_by_id.get(off_id) else {
            continue;
        };
        if conn.get("enabled").and_then(Value::as_bool) == Some(false)
            || off.get("enabled").and_then(Value::as_bool) == Some(false)
            || off.get("stale").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        if !conn
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or("")
            .eq_ignore_ascii_case("local_cli")
        {
            continue;
        }
        let pa_id = conn
            .get("provider_access_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let Some(pa) = pa_by_id.get(pa_id) else {
            continue;
        };
        if pa.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let provider_id = pa.get("provider_id").and_then(Value::as_str).unwrap_or("");
        let (driver, subscription) = match provider_id {
            "local_cli:antigravity" => ("acp", "antigravity"),
            "local_cli:opencode" => ("opencode_acp", "opencode"),
            _ => continue,
        };
        let model_id = off
            .get("model")
            .and_then(|m| m.get("model_id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let wire_model_id = dep
            .get("wire_model_id")
            .and_then(Value::as_str)
            .unwrap_or(model_id)
            .trim();
        if model_id.is_empty() || wire_model_id.is_empty() {
            continue;
        }
        let explicit_creator = off
            .get("model")
            .and_then(|m| m.get("creator_id"))
            .and_then(Value::as_str);
        let model_val =
            explicit_creator.and_then(|cid| model_by_key.get(&(cid, model_id)).copied());
        let is_unverified =
            tofu_model_routing::auto_discovery::is_unverified_offering(off, model_val);
        if req_set.is_empty() && is_unverified {
            continue;
        }
        // Skip image/audio/embedding-only models
        let ml = model_id.to_ascii_lowercase();
        let off_caps: Vec<String> = off
            .get("capabilities")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if (req_set.is_empty()
            && tofu_model_routing::auto_discovery::is_chat_picker_excluded(model_id, &off_caps))
            || ml.contains("embedding")
            || ml.contains("image")
            || ml.contains("audio")
            || ml.contains("tts")
            || ml.contains("orchestrator")
        {
            continue;
        }
        if excl.as_deref() == Some(ml.as_str()) {
            continue;
        }
        if !req_set.is_empty() && !req_set.contains(&ml) {
            continue;
        }
        if !seen_models.insert(ml) {
            continue;
        }
        let family = iteration::infer_creator_family(model_id, explicit_creator);
        let is_auto_admitted = tofu_model_routing::auto_discovery::is_auto_admitted_offering(off);
        let is_speed_premium_bool =
            tofu_model_routing::traversal::is_speed_premium_candidate(model_id, off, model_val);
        let is_speed_premium = u8::from(is_speed_premium_bool);
        let is_free = off.get("free_tier").and_then(Value::as_bool) == Some(true)
            || off.get("service_tier").and_then(Value::as_str) == Some("free");
        let known_price_usd = if is_free {
            Some(0.0)
        } else {
            let extract = |val: Option<&Value>| -> Option<f64> {
                let pricing = val.and_then(Value::as_object)?;
                let inp = pricing.get("input").and_then(Value::as_f64)?;
                let out = pricing.get("output").and_then(Value::as_f64)?;
                if inp.is_finite() && out.is_finite() && inp >= 0.0 && out >= 0.0 {
                    Some(0.85 * inp + 0.15 * out)
                } else {
                    None
                }
            };
            extract(off.get("actual_pricing"))
                .or_else(|| model_val.and_then(|m| extract(m.get("list_pricing"))))
                .or_else(|| {
                    crate::engine::cost::lookup_model_pricing(model_id, None)
                        .map(|p| 0.85 * p.input_per_million + 0.15 * p.output_per_million)
                })
        };
        let context_window = off
            .get("context_window")
            .and_then(Value::as_i64)
            .or_else(|| model_val.and_then(|m| m.get("context_window").and_then(Value::as_i64)))
            .unwrap_or(0);
        let display_name = model_val
            .and_then(|m| m.get("display_name").and_then(Value::as_str))
            .or_else(|| off.get("display_name").and_then(Value::as_str));
        let entry = tofu_model_routing::capability_rank::build_capability_entry(
            explicit_creator.unwrap_or(""),
            model_id,
            display_name,
            off.as_object(),
            model_val.and_then(Value::as_object),
            is_unverified,
            is_auto_admitted,
            is_speed_premium_bool,
            false,
            u8::from(!is_free),
            context_window,
            known_price_usd,
            aa_snapshot.as_deref(),
            now_secs,
        );
        let priority = off
            .get("priority")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        raw.push(ScoredCliCandidate {
            cand: LocalCliCandidate {
                model_id: model_id.to_string(),
                wire_model_id: wire_model_id.to_string(),
                creator_family: family,
                provider_id: provider_id.to_string(),
                driver: driver.to_string(),
                subscription: subscription.to_string(),
            },
            entry,
            is_auto_admitted,
            is_speed_premium,
            priority,
        });
    }

    let mut any_aa = false;
    if req_set.is_empty() {
        if raw.iter().any(|c| !c.is_auto_admitted) {
            raw.retain(|c| !c.is_auto_admitted);
        }
        if raw.iter().any(|c| c.is_speed_premium == 0) {
            raw.retain(|c| c.is_speed_premium == 0);
        }
        let mut entries: Vec<tofu_model_routing::capability_rank::CapabilityEntry> =
            raw.iter().map(|c| c.entry.clone()).collect();
        tofu_model_routing::capability_rank::annotate_pool_dominance(
            &mut entries,
            tofu_model_routing::capability_rank::CapabilityGoal::QualityFirst,
        );
        any_aa = entries.iter().any(|e| e.aa_intelligence.is_some());
        for (cand, entry) in raw.iter_mut().zip(entries) {
            cand.entry = entry;
        }
        raw.sort_by(|a, b| {
            tofu_model_routing::capability_rank::compare_capability(
                &a.entry,
                &b.entry,
                tofu_model_routing::capability_rank::CapabilityGoal::QualityFirst,
                any_aa,
            )
            .then_with(|| a.priority.cmp(&b.priority))
            .then_with(|| a.cand.model_id.cmp(&b.cand.model_id))
        });
    }

    // Prioritize diverse creator families among frontier non-superseded models
    // first, then remaining frontier models, then remaining tail candidates.
    let is_frontier = |c: &ScoredCliCandidate| -> bool {
        !c.entry.is_speed_premium
            && !c.entry.lineage_superseded
            && if any_aa {
                c.entry.aa_intelligence.is_some()
            } else {
                !c.entry.pareto_dominated
            }
    };
    let mut selected = Vec::new();
    let mut seen_fams = HashSet::new();
    for entry in raw.iter().filter(|c| is_frontier(c)) {
        if seen_fams.insert(entry.cand.creator_family.clone()) {
            selected.push(entry.cand.clone());
            if selected.len() >= limit {
                return selected;
            }
        }
    }
    for entry in raw.iter().filter(|c| is_frontier(c)) {
        if !selected.iter().any(|s| s.model_id == entry.cand.model_id) {
            selected.push(entry.cand.clone());
            if selected.len() >= limit {
                return selected;
            }
        }
    }
    for entry in &raw {
        if seen_fams.insert(entry.cand.creator_family.clone())
            && !selected.iter().any(|s| s.model_id == entry.cand.model_id)
        {
            selected.push(entry.cand.clone());
            if selected.len() >= limit {
                return selected;
            }
        }
    }
    for entry in raw {
        if !selected.iter().any(|s| s.model_id == entry.cand.model_id) {
            selected.push(entry.cand);
            if selected.len() >= limit {
                break;
            }
        }
    }
    selected
}

/// Execute a single read-only JSON review turn via ToFu's authorized `tofu-agent-runtime`
/// ACP bridge (`local_cli:antigravity` or `local_cli:opencode`).
pub(super) fn call_local_cli_model_json(
    workspace: &Path,
    conversation_id: &str,
    cand: &LocalCliCandidate,
    system_prompt: &str,
    user_prompt: &str,
    vision_sheet_paths: &[PathBuf],
) -> Result<(Value, bool), String> {
    use tofu_agent_runtime::acp::AcpRuntime;
    use tofu_agent_runtime::contracts::{RuntimeBinding, TurnRequest, TurnStatus};

    let cwd_str = workspace.to_string_lossy().into_owned();
    let mut options = BTreeMap::new();
    options.insert("subscription".to_string(), json!(cand.subscription));
    options.insert("mcp_servers".to_string(), json!([]));
    let binding = RuntimeBinding {
        runtime_instance_id: format!("paper-panel-{}-{}", cand.subscription, now_millis()),
        driver: cand.driver.clone(),
        environment_id: "local".to_string(),
        executable: String::new(),
        cwd: cwd_str.clone(),
        model_provider: cand.provider_id.clone(),
        options,
    };
    let mut runtime = AcpRuntime::new(binding)
        .map_err(|e| format!("local_cli '{}' init failed: {e}", cand.model_id))?;
    let mut sess_meta = BTreeMap::new();
    sess_meta.insert("system_prompt".to_string(), json!(system_prompt));
    let session = runtime
        .open_session(conversation_id, &cwd_str, &sess_meta)
        .map_err(|e| format!("local_cli '{}' session open failed: {e}", cand.model_id))?;

    let mut prompt = format!(
        "STRICT READ-ONLY REVIEW MODE: Do NOT modify, create, or delete any files and do NOT run shell commands. Return ONLY the single raw JSON object specified below.\n\n[SYSTEM INSTRUCTIONS]\n{system_prompt}\n\n"
    );
    let mut attached_paths = false;
    if !vision_sheet_paths.is_empty() {
        attached_paths = true;
        prompt.push_str("[RENDERED MANUSCRIPT PAGE SHEETS & FIGURES TO INSPECT READ-ONLY]\n");
        for p in vision_sheet_paths.iter().take(6) {
            prompt.push_str(&format!("- {}\n", p.display()));
        }
        prompt.push('\n');
    }
    prompt.push_str(user_prompt);

    let turn_req = TurnRequest {
        text: prompt,
        model: cand.wire_model_id.clone(),
        workspace: cwd_str,
        approval_policy: "never".to_string(),
        local_images: Vec::new(),
        metadata: BTreeMap::new(),
    };
    let turn_res = runtime.run_turn(&session, &turn_req, &mut |_| {});
    let _ = runtime.close_session(&session);
    let turn = turn_res.map_err(|e| format!("local_cli '{}' turn failed: {e}", cand.model_id))?;
    if turn.status != TurnStatus::Completed {
        return Err(format!(
            "local_cli '{}' ended with {:?}: {}",
            cand.model_id, turn.status, turn.error
        ));
    }
    let parsed = parse_json_resilient(&turn.text).map_err(|e| {
        format!(
            "local_cli '{}' returned non-JSON review payload ({} chars): {e}",
            cand.model_id,
            turn.text.len()
        )
    })?;
    Ok((parsed, attached_paths))
}

fn load_or_init_issue_ledger(project_dir: &Path, manuscript_rel: &str) -> PaperIssueLedger {
    let path = project_dir.join(".tofu/issue_ledger.json");
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(ledger) = serde_json::from_str::<PaperIssueLedger>(&raw) {
            return ledger;
        }
    }
    PaperIssueLedger::new(manuscript_rel)
}

fn collect_manuscript_file_snapshot(project_dir: &Path) -> BTreeMap<String, Value> {
    let mut snap = BTreeMap::new();
    let mut dirs_to_scan = vec![project_dir.to_path_buf()];
    for sub in ["sections", "tables", "figures", "algorithms"] {
        let p = project_dir.join(sub);
        if p.is_dir() {
            dirs_to_scan.push(p);
        }
    }
    for dir in dirs_to_scan {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let include = matches!(ext.as_str(), "tex" | "bib" | "pdf");
            if !include {
                continue;
            }
            let Ok(rel) = path.strip_prefix(project_dir) else {
                continue;
            };
            let rel_str = rel.to_string_lossy().replace('\\', "/");
            let Some(sha) = sha256_file_hex(&path) else {
                continue;
            };
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let lines = if matches!(ext.as_str(), "tex" | "bib") {
                std::fs::read_to_string(&path)
                    .map(|s| s.lines().count() as u64)
                    .unwrap_or(0)
            } else {
                0
            };
            snap.insert(
                rel_str,
                json!({
                    "sha256": sha,
                    "bytes": bytes,
                    "lines": lines,
                }),
            );
        }
    }
    snap
}

fn save_panel_review_snapshot(project_dir: &Path) {
    let snap = collect_manuscript_file_snapshot(project_dir);
    let _ = write_json_atomic(
        &project_dir.join(".tofu/last_panel_snapshot.json"),
        &json!({
            "schema": "tofu.paper.panel-snapshot/v1",
            "captured_at_ms": now_millis(),
            "files": snap,
        }),
    );
}

fn capture_snapshot_diff_stat(project_dir: &Path) -> Option<String> {
    let prev_path = project_dir.join(".tofu/last_panel_snapshot.json");
    let raw = std::fs::read_to_string(&prev_path).ok()?;
    let prev_val: Value = serde_json::from_str(&raw).ok()?;
    let prev_files = prev_val.get("files").and_then(Value::as_object)?;
    let curr_files = collect_manuscript_file_snapshot(project_dir);

    let mut lines: Vec<String> = Vec::new();
    for (rel, curr) in &curr_files {
        let c_sha = curr["sha256"].as_str().unwrap_or("");
        let c_bytes = curr["bytes"].as_u64().unwrap_or(0) as i64;
        let c_lines = curr["lines"].as_u64().unwrap_or(0) as i64;
        match prev_files.get(rel) {
            None => {
                if c_lines > 0 {
                    lines.push(format!(
                        "  {rel} | ADDED ({c_lines} lines, {c_bytes} bytes)"
                    ));
                } else {
                    lines.push(format!("  {rel} | ADDED (binary, {c_bytes} bytes)"));
                }
            }
            Some(prev) => {
                let p_sha = prev["sha256"].as_str().unwrap_or("");
                if p_sha != c_sha {
                    let p_bytes = prev["bytes"].as_u64().unwrap_or(0) as i64;
                    let p_lines = prev["lines"].as_u64().unwrap_or(0) as i64;
                    let d_bytes = c_bytes - p_bytes;
                    if c_lines > 0 || p_lines > 0 {
                        let d_lines = c_lines - p_lines;
                        lines.push(format!(
                            "  {rel} | MODIFIED ({p_lines} -> {c_lines} lines, delta {d_lines:+} lines, {d_bytes:+} bytes)"
                        ));
                    } else {
                        lines.push(format!(
                            "  {rel} | MODIFIED (binary sha changed, {p_bytes} -> {c_bytes} bytes, delta {d_bytes:+} bytes)"
                        ));
                    }
                }
            }
        }
    }
    for rel in prev_files.keys() {
        if !curr_files.contains_key(rel) {
            lines.push(format!("  {rel} | REMOVED"));
        }
    }
    if lines.is_empty() {
        Some(
            "(no manuscript .tex/.bib/.pdf changes detected since previous panel review)"
                .to_string(),
        )
    } else {
        Some(format!(
            "Manuscript changes since previous panel review ({} file(s) changed):\n{}",
            lines.len(),
            lines.join("\n")
        ))
    }
}

fn capture_git_diff_stat(project_dir: &Path) -> String {
    // 1. Prefer exact round-to-round manuscript snapshot diff (immune to uncommitted
    //    working trees and stale repo-wide ancestor commits like HEAD~1..HEAD).
    if let Some(snap_diff) = capture_snapshot_diff_stat(project_dir) {
        return snap_diff;
    }
    // 2. Otherwise inspect uncommitted working-tree changes scoped to `project_dir` FIRST.
    let mut cmd_wt = std::process::Command::new("git");
    cmd_wt
        .args(["diff", "--stat", "HEAD", "--", "."])
        .current_dir(project_dir);
    if let Ok(out) = run_paper_subprocess(
        &mut cmd_wt,
        std::time::Duration::from_secs(5),
        16 * 1024,
        "git-diff-wt",
    ) {
        let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !s.is_empty() {
            return s;
        }
    }
    // 3. Only if working tree is clean, inspect last commit scoped to `project_dir`.
    let mut cmd_head = std::process::Command::new("git");
    cmd_head
        .args(["diff", "--stat", "HEAD~1..HEAD", "--", "."])
        .current_dir(project_dir);
    if let Ok(out) = run_paper_subprocess(
        &mut cmd_head,
        std::time::Duration::from_secs(5),
        16 * 1024,
        "git-diff-stat",
    ) {
        return String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    String::new()
}

fn parse_issue_resolutions(val: Option<&Value>) -> Vec<IssueResolutionVerdict> {
    let Some(arr) = val.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|item| {
            let id = item.get("id").and_then(Value::as_str)?.trim().to_string();
            if id.is_empty() {
                return None;
            }
            let st_raw = item
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("open")
                .trim()
                .to_ascii_lowercase();
            let status = match st_raw.as_str() {
                "resolved" => PaperIssueStatus::Resolved,
                "partially_resolved" | "partial" => PaperIssueStatus::PartiallyResolved,
                "unresolved_cosmetic" | "cosmetic" => PaperIssueStatus::UnresolvedCosmetic,
                _ => PaperIssueStatus::Open,
            };
            let evidence_note = item
                .get("evidence_note")
                .or_else(|| item.get("note"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            Some(IssueResolutionVerdict {
                id,
                status,
                evidence_note,
            })
        })
        .collect()
}

/// Invoke one resolved model cleanly across all 4 wire protocols (`OpenAi`, `Responses`,
/// `Anthropic`, `Gemini`), attaching optional vision images ONLY when the model supports vision.
#[allow(clippy::too_many_arguments)]
pub(crate) fn call_resolved_model_json(
    owner_user_id: u64,
    data_root: Option<&Path>,
    oauth_manager: Option<&Arc<OAuthTokenManager>>,
    circuit_breaker: Option<&Arc<ProviderCircuitBreaker>>,
    conversation_id: &str,
    caller_role: &str,
    selection_reason: &str,
    model_id: &str,
    resolved_routes: &[ResolvedProviderRoute],
    system_prompt: &str,
    user_prompt: &str,
    vision_images: &[MessageImage],
    max_tokens: u64,
    cancel: &CancelToken,
) -> Result<(Value, bool), String> {
    if resolved_routes.is_empty() {
        return Err(format!(
            "no authorized endpoints resolved for model '{model_id}'"
        ));
    }
    let _audit_scope = tofu_core_utils::llm_audit::AuditScopeGuard::enter(
        tofu_core_utils::llm_audit::AuditContext {
            process: String::new(),
            caller: caller_role.to_owned(),
            selection_reason: selection_reason.to_owned(),
            conversation_id: conversation_id.to_owned(),
            turn_id: String::new(),
        },
    );
    let targets: Vec<WireEndpointTarget> = resolved_routes
        .iter()
        .cloned()
        .map(|r| WireEndpointTarget::from_resolved(r, max_tokens))
        .collect();
    let supports_vision = !vision_images.is_empty()
        && targets
            .first()
            .is_some_and(|t| model_supports_vision(model_id, t.inference_profile.as_ref()));

    use tofu_core_utils::network_auth::route_specs::ProxyEnvironment;
    let transport = match data_root {
        Some(root) => {
            crate::engine::provider_wire::model_transport_for_data_root(owner_user_id, root)
        }
        None => HttpStreamingTransport::with_environment(ProxyEnvironment::capture()).map(Arc::new),
    }
    .map_err(|e| format!("failed to initialize HTTP streaming transport: {e:?}"))?;
    let mut routes = HashMap::new();
    routes.insert(model_id.to_owned(), targets);
    let provider = ResilientStreamingProvider {
        routes,
        transport,
        retry: RetryBackoffConfig {
            max_retries_per_endpoint: 1,
            max_total_attempts: 4,
            ..RetryBackoffConfig::default()
        },
        temperature: Some(0.0),
        tools: None,
        reasoning: None,
        lineage: format!("paper-panel:{model_id}"),
        working_dir: String::new(),
        trace_id: format!("paper-panel-{}", now_millis()),
        sleep_fn: None,
        circuit_breaker: circuit_breaker.cloned(),
        wire_extras: None,
        oauth_manager: oauth_manager.cloned(),
        owner_user_id,
        lazy_fallback_routes: None,
    };

    let build_msgs = |u_text: &str, include_images: bool| -> Vec<Message> {
        let mut user_msg = Message::text(Role::User, u_text);
        if include_images {
            user_msg.images = vision_images.to_vec();
        }
        vec![Message::text(Role::System, system_prompt), user_msg]
    };

    let req = ProviderRequest::new(
        model_id.to_owned(),
        build_msgs(user_prompt, supports_vision),
        1,
        true,
    );
    let (mut outcome, _) = provider.stream_with_stats(&req, &mut |_| {}, cancel);
    let mut used_vision = supports_vision;

    // Graceful degradation if a vision attachment fails upstream or returns empty text: retry text-only once.
    let completed_nonempty = |out: &ProviderOutcome| -> bool {
        matches!(out, ProviderOutcome::Completed { text, .. } if !text.trim().is_empty())
    };
    if supports_vision && !completed_nonempty(&outcome) {
        let text_req =
            ProviderRequest::new(model_id.to_owned(), build_msgs(user_prompt, false), 1, true);
        let (retry_out, _) = provider.stream_with_stats(&text_req, &mut |_| {}, cancel);
        outcome = retry_out;
        used_vision = false;
    }

    let text = match outcome {
        ProviderOutcome::Completed { text, .. } => {
            if text.trim().is_empty() {
                return Err(format!("model '{model_id}' returned empty response"));
            }
            text
        }
        ProviderOutcome::HttpError { status, detail, .. } => {
            return Err(format!("model '{model_id}' HTTP {status}: {detail}"));
        }
        other => {
            return Err(format!(
                "model '{model_id}' did not complete cleanly: {other:?}"
            ));
        }
    };

    match parse_json_resilient(&text) {
        Ok(val) => Ok((val, used_vision)),
        Err(first_err) => {
            let snippet: String = text.chars().take(16_000).collect();
            let repair_sys = "You are a strict JSON formatter. Convert the provided completed draft into ONLY one valid raw JSON object matching the schema described in the original prompt. Preserve all judgments and scores faithfully; do not invent missing-manuscript placeholders.";
            let repair_prompt = format!(
                "The previous output could not be parsed as strict JSON ({first_err}).\n\
                 Convert the completed draft below into ONLY one valid JSON object (no markdown fences, no prose outside JSON).\n\n\
                 Draft output:\n{snippet}"
            );
            let repair_req = ProviderRequest::new(
                model_id.to_owned(),
                vec![
                    Message::text(Role::System, repair_sys),
                    Message::text(Role::User, repair_prompt),
                ],
                1,
                true,
            );
            let _repair_scope = tofu_core_utils::llm_audit::AuditScopeGuard::enter(
                tofu_core_utils::llm_audit::AuditContext {
                    process: String::new(),
                    caller: format!("{caller_role}:json_repair"),
                    selection_reason: selection_reason.to_owned(),
                    conversation_id: conversation_id.to_owned(),
                    turn_id: String::new(),
                },
            );
            let (repair_out, _) = provider.stream_with_stats(&repair_req, &mut |_| {}, cancel);
            let ProviderOutcome::Completed { text: repaired, .. } = repair_out else {
                return Err(format!(
                    "model '{model_id}' JSON repair failed after initial parse error: {first_err}"
                ));
            };
            if repaired.trim().is_empty() {
                return Err(format!(
                    "model '{model_id}' returned empty JSON repair after initial parse error: {first_err}"
                ));
            }
            let val = parse_json_resilient(&repaired)
                .map_err(|e| format!("model '{model_id}' returned unparseable JSON: {e}"))?;
            Ok((val, used_vision))
        }
    }
}

fn is_missing_manuscript_placeholder(verdict: &PanelReviewerVerdict) -> bool {
    let mut hay = verdict.summary.to_ascii_lowercase();
    for f in &verdict.fatal_flaws {
        hay.push(' ');
        hay.push_str(&f.to_ascii_lowercase());
    }
    for audit in verdict.section_audits.values() {
        if !audit.benchmark_gap.is_empty() {
            hay.push(' ');
            hay.push_str(&audit.benchmark_gap.to_ascii_lowercase());
        }
    }
    const MARKERS: &[&str] = &[
        "no manuscript was included",
        "no manuscript was provided",
        "no manuscript was supplied",
        "no manuscript, figures",
        "the manuscript is absent",
        "manuscript is absent",
        "manuscript was absent",
        "no abstract was provided",
        "no introduction was provided",
        "no reviewable manuscript",
        "no manuscript content",
        "contains no manuscript",
        "contains no reviewable manuscript",
        "missing manuscript: no assessable paper",
        "no paper was supplied",
        "no paper was provided",
        "no paper was included",
        "no paper was submitted for review",
        "empty previous-output snippet",
        "schema-required placeholders",
    ];
    if MARKERS.iter().any(|m| hay.contains(m)) {
        return true;
    }
    let all_floor_dims = verdict.venue_overall <= 1.0
        && verdict.strengths.is_empty()
        && verdict.dimensions.novelty_and_thesis <= 1.0
        && verdict.dimensions.technical_soundness <= 1.0
        && verdict.dimensions.experimental_rigor <= 1.0
        && verdict.dimensions.writing_and_layout <= 1.0;
    all_floor_dims
        && (hay.contains("absent")
            || hay.contains("were included in the submission")
            || hay.contains("not provided")
            || hay.contains("nothing was provided"))
}

pub(super) fn is_missing_image_placeholder(audit: &Value) -> bool {
    let mut hay = String::new();
    for k in [
        "reconstructed_mechanism",
        "reconstructed_message",
        "headline_quantitative_takeaway",
    ] {
        if let Some(s) = audit.get(k).and_then(Value::as_str) {
            hay.push(' ');
            hay.push_str(&s.to_ascii_lowercase());
        }
    }
    for arr_k in ["ambiguities", "visual_defects"] {
        if let Some(arr) = audit.get(arr_k).and_then(Value::as_array) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    hay.push(' ');
                    hay.push_str(&s.to_ascii_lowercase());
                }
            }
        }
    }
    const IMG_MARKERS: &[&str] = &[
        "no image was provided",
        "no image provided",
        "no figure was provided",
        "no figure provided",
        "cannot see the image",
        "cannot view the figure",
        "image is missing",
        "without an image",
    ];
    IMG_MARKERS.iter().any(|m| hay.contains(m))
}

pub(super) fn filter_vision_capable_candidates(
    candidates: Vec<(String, String, Vec<ResolvedProviderRoute>)>,
) -> Vec<(String, String, Vec<ResolvedProviderRoute>)> {
    candidates
        .into_iter()
        .filter(|(m_id, _, routes)| {
            routes
                .first()
                .is_some_and(|r| model_supports_vision(m_id, r.inference_profile.as_ref()))
        })
        .collect()
}

fn resolve_manuscript_paths(
    workspace: &Path,
    args: &Value,
) -> Result<(PathBuf, PathBuf, Option<PathBuf>, Value), String> {
    let raw_dir = args
        .get("project_dir")
        .or_else(|| args.get("tex_path"))
        .or_else(|| args.get("manuscript_path"))
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("paper");
    let target = resolve_confined_path(workspace, raw_dir)?;
    let (project_dir, explicit_tex) =
        if target.is_file() && target.extension().is_some_and(|e| e == "tex" || e == "ltx") {
            (
                target
                    .parent()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| workspace.to_path_buf()),
                Some(target),
            )
        } else {
            (target, None)
        };
    let meta = std::fs::read_to_string(project_dir.join(".tofu_paper_meta.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .unwrap_or(Value::Null);
    let main_tex = if let Some(explicit) = explicit_tex {
        explicit
    } else if let Some(mf) = args
        .get("main_file")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        project_dir.join(mf)
    } else if let Some(entry) = tex_diagnostics::declared_entry_tex(&meta) {
        project_dir.join(entry)
    } else {
        project_dir.join("main.tex")
    };
    let stem = main_tex
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("main");
    let pdf_candidates = [
        project_dir.join(format!("{stem}.pdf")),
        project_dir.join("build").join(format!("{stem}.pdf")),
        project_dir.join("main.pdf"),
    ];
    let pdf_path = pdf_candidates.into_iter().find(|p| p.is_file());
    Ok((project_dir, main_tex, pdf_path, meta))
}

fn extract_manuscript_full_text(
    project_dir: &Path,
    main_tex: &Path,
    pdf_path: Option<&Path>,
) -> String {
    if let Some(pdf) = pdf_path {
        if let Ok(bytes) = std::fs::read(pdf) {
            if let Some(text) = tofu_paper::pdf_text::extract_manuscript_text(&bytes) {
                if text.trim().len() >= 400 {
                    return text;
                }
            }
        }
    }
    let mut parts = Vec::new();
    let main_rel = main_tex
        .strip_prefix(project_dir)
        .unwrap_or(main_tex)
        .to_string_lossy()
        .replace('\\', "/");
    if let Ok((expanded_tex, _)) = tex_diagnostics::expand_entry_sources(project_dir, &main_rel) {
        for (rel, raw_content, _) in expanded_tex {
            parts.push(format!("=== FILE: {rel} ===\n{raw_content}"));
        }
    }
    if parts.is_empty() {
        if let Ok(raw) = std::fs::read_to_string(main_tex) {
            parts.push(raw);
        }
    }
    parts.join("\n\n")
}

fn take_bounded_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let head_cap = (max_chars * 3) / 4;
    let tail_cap = max_chars.saturating_sub(head_cap + 64);
    let head: String = s.chars().take(head_cap).collect();
    let total = s.chars().count();
    let tail: String = s.chars().skip(total.saturating_sub(tail_cap)).collect();
    format!("{head}\n\n... [middle appendix/tables omitted for review prompt budget] ...\n\n{tail}")
}

fn read_optional_json_file(path: &Path) -> Option<Value> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()
}

pub(super) fn write_json_atomic(path: &Path, value: &Value) -> Result<(), String> {
    let encoded = serde_json::to_vec_pretty(value)
        .map_err(|e| format!("failed to serialize {}: {e}", path.display()))?;
    tofu_bytes_util::fs_safe::write_file_atomic(path, &encoded)
        .map_err(|e| format!("failed to commit {}: {e}", path.display()))
}

fn load_or_init_ledger(project_dir: &Path, manuscript_rel: &str, venue: &str) -> IterationLedger {
    let path = project_dir.join(".tofu/paper_iteration_ledger.json");
    if let Ok(bytes) = std::fs::read(&path) {
        if let Ok(ledger) = serde_json::from_slice::<IterationLedger>(&bytes) {
            if ledger.schema == ITERATION_LEDGER_SCHEMA {
                return ledger;
            }
        }
    }
    IterationLedger::new(manuscript_rel, venue)
}

fn save_ledger(project_dir: &Path, ledger: &IterationLedger) -> Result<(), String> {
    let val = serde_json::to_value(ledger)
        .map_err(|e| format!("failed to encode iteration ledger: {e}"))?;
    write_json_atomic(&project_dir.join(".tofu/paper_iteration_ledger.json"), &val)
}

pub(super) fn parse_string_vec(val: Option<&Value>) -> Vec<String> {
    val.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn parse_dimensions(val: Option<&Value>, fallback: f64) -> PanelDimensionScores {
    let get = |k: &str, alt: &str| -> f64 {
        val.and_then(|o| o.get(k).or_else(|| o.get(alt)))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(1.0, 10.0))
            .unwrap_or(fallback.clamp(1.0, 10.0))
    };
    PanelDimensionScores {
        novelty_and_thesis: get("novelty_and_thesis", "novelty"),
        literature_and_positioning: get("literature_and_positioning", "literature"),
        technical_soundness: get("technical_soundness", "soundness"),
        experimental_rigor: get("experimental_rigor", "experiments"),
        analysis_and_insight: get("analysis_and_insight", "analysis"),
        figures_and_visual_clarity: get("figures_and_visual_clarity", "figures"),
        writing_and_layout: get("writing_and_layout", "clarity"),
    }
}

/// Copy key manuscript files into `.tofu/paper_generations/gen_<N>/` before a full restart or pivot.
fn archive_generation_snapshot(project_dir: &Path, generation: u32) -> Result<PathBuf, String> {
    let archive_dir = project_dir
        .join(".tofu")
        .join("paper_generations")
        .join(format!("gen_{generation}"));
    std::fs::create_dir_all(&archive_dir)
        .map_err(|e| format!("failed to create generation archive dir: {e}"))?;

    fn copy_tree(src: &Path, dst: &Path, depth: usize) -> Result<(), String> {
        if depth > 4 {
            return Ok(());
        }
        let Ok(entries) = std::fs::read_dir(src) else {
            return Ok(());
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".tofu"
                || name_str == ".git"
                || name_str == "build"
                || name_str == "previews"
                || name_str == "__pycache__"
            {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let target = dst.join(&name);
            if meta.is_dir() {
                std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                copy_tree(&p, &target, depth + 1)?;
            } else if meta.is_file() && meta.len() <= 20 * 1024 * 1024 {
                let _ = std::fs::copy(&p, &target);
            }
        }
        Ok(())
    }

    copy_tree(project_dir, &archive_dir, 0)?;
    for receipt_name in [
        "paper_panel_review.json",
        "paper_novelty_audit.json",
        "figure_audits.json",
        "issue_ledger.json",
    ] {
        let src = project_dir.join(".tofu").join(receipt_name);
        if src.is_file() {
            let _ = std::fs::copy(&src, archive_dir.join(receipt_name));
        }
    }
    Ok(archive_dir)
}

/// Execute `paper_panel_review`: unbiased multi-model CCF-A conference panel review,
/// status check, or archived pivot / restart-from-scratch transition.
pub fn run_paper_panel_review(ctx: &PaperPanelContext<'_>, args: &Value) -> Result<String, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("review")
        .trim()
        .to_ascii_lowercase();
    let (project_dir, main_tex, pdf_path, meta) = resolve_manuscript_paths(ctx.workspace, args)?;
    let venue = args
        .get("venue")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| meta["venue"].as_str().filter(|s| !s.trim().is_empty()))
        .unwrap_or("icml")
        .to_string();
    let manuscript_rel = rel_display(
        ctx.workspace,
        pdf_path.as_deref().unwrap_or(main_tex.as_path()),
    );

    if action == "status" {
        let panel_path = project_dir.join(".tofu/paper_panel_review.json");
        let ledger = load_or_init_ledger(&project_dir, &manuscript_rel, &venue);
        let panel = read_optional_json_file(&panel_path);
        let live_sha = pdf_path.as_deref().and_then(sha256_file_hex);
        let fresh = match (panel.as_ref(), live_sha.as_deref()) {
            (Some(p), Some(sha)) => p["pdf_sha256"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(sha)),
            _ => false,
        };
        return Ok(json!({
            "ok": true,
            "action": "status",
            "venue": venue,
            "manuscript": manuscript_rel,
            "live_pdf_sha256": live_sha,
            "panel_receipt_fresh": fresh,
            "panel_review": panel,
            "iteration_ledger": ledger,
        })
        .to_string());
    }

    if action == "triage_ledger" || action == "prune_ledger" {
        let mut issue_ledger = load_or_init_issue_ledger(&project_dir, &manuscript_rel);
        let latest_receipt =
            read_optional_json_file(&project_dir.join(".tofu/paper_panel_review.json"))
                .and_then(|v| serde_json::from_value::<MultiModelPanelReceipt>(v).ok());
        let open_before = issue_ledger.open_issues().len();
        let retired = issue_ledger.triage_stale_issues(latest_receipt.as_ref());
        let open_after = issue_ledger.open_issues().len();
        write_json_atomic(
            &project_dir.join(".tofu/issue_ledger.json"),
            &serde_json::to_value(&issue_ledger).unwrap_or(Value::Null),
        )?;
        return Ok(json!({
            "ok": true,
            "action": "triage_ledger",
            "manuscript": manuscript_rel,
            "open_before": open_before,
            "retired_count": retired,
            "open_after": open_after,
            "issue_ledger_path": rel_display(ctx.workspace, &project_dir.join(".tofu/issue_ledger.json")),
        })
        .to_string());
    }

    if action == "study_exemplars" || action == "exemplars" || action == "crawl_exemplars" {
        let main_tex_raw = std::fs::read_to_string(&main_tex).unwrap_or_default();
        let (extracted_title, extracted_abs) = extract_tex_title_and_abstract(&main_tex_raw);
        let title = args
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&extracted_title)
            .to_string();
        let abs_txt = args
            .get("abstract")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&extracted_abs)
            .to_string();
        let fetch_live = args
            .get("fetch_live")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let explicit_ids = parse_string_vec(args.get("arxiv_ids"));
        let live_studies = if fetch_live || !explicit_ids.is_empty() {
            fetch_live_arxiv_exemplar_studies(ctx.web_config, ctx.cancel, &title, &explicit_ids, 3)
        } else {
            Vec::new()
        };
        let mut dossier = exemplar_study::build_exemplar_craft_brief(&title, &abs_txt, &venue, &[]);
        if let Some(obj) = dossier.as_object_mut() {
            obj.insert("live_arxiv_studies".into(), json!(live_studies));
            obj.insert("studied_at_ms".into(), json!(now_millis()));
        }
        let dossier_path = project_dir.join(".tofu/paper_exemplar_dossier.json");
        write_json_atomic(&dossier_path, &dossier)?;
        return Ok(json!({
            "ok": true,
            "action": "study_exemplars",
            "venue": venue,
            "dossier_path": rel_display(ctx.workspace, &dossier_path),
            "dossier": dossier,
            "next_step_hint": "Use `dossier.craft_targets` and `dossier.four_figure_categories` to guide from-scratch drafting or iterative redesign: compose all 4 figure categories with `paper_figure(action='compose_figure'|'render_html')` + `{{MATH:...}}`, keep Abstract <=215w with <=4 numbers and 0 \\textbf/\\texttt/p-values, write narrative Experiments rather than numeric logs, then run `paper_compile` + `paper_audit` + `paper_panel_review`."
        })
        .to_string());
    }

    if action == "restart_from_scratch" || action == "pivot" {
        let mut ledger = load_or_init_ledger(&project_dir, &manuscript_rel, &venue);
        let gen = ledger.current_generation;
        let archive_dir = archive_generation_snapshot(&project_dir, gen)?;
        let archive_rel = rel_display(ctx.workspace, &archive_dir);
        let mut why_failed = parse_string_vec(args.get("why_failed"));
        if why_failed.is_empty() {
            if let Some(reason) = args
                .get("reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                why_failed.push(reason.to_string());
            }
        }
        let killed_claims = parse_string_vec(args.get("killed_claims"));
        let surviving = parse_string_vec(args.get("surviving_verified_facts"));
        let new_hypothesis = args
            .get("new_direction_hypothesis")
            .or_else(|| args.get("new_direction"))
            .and_then(Value::as_str)
            .unwrap_or("Reframed research thesis addressing panel fatal flaws")
            .trim()
            .to_string();
        let pm = GenerationPostMortem {
            generation: gen,
            archived_at_ms: now_millis(),
            archive_rel_path: Some(archive_rel.clone()),
            trigger_action: if action == "restart_from_scratch" {
                IterationAction::RestartFromScratch
            } else {
                IterationAction::ReframeNoveltyAndMethod
            },
            why_failed,
            killed_claims,
            surviving_verified_facts: surviving,
            new_direction_hypothesis: new_hypothesis,
        };
        let pm_val = serde_json::to_value(&pm).unwrap_or(Value::Null);
        let _ = write_json_atomic(&archive_dir.join("post_mortem.json"), &pm_val);
        // Emit a clean from-scratch rebuild contract combining surviving verified facts,
        // killed anti-patterns, and the 22-paper CCF-A Best/Oral craft dossier.
        let exemplar_dossier = exemplar_study::build_exemplar_craft_brief(
            &pm.new_direction_hypothesis,
            &pm.surviving_verified_facts.join(" "),
            &venue,
            &[],
        );
        let prior_pivot_diagnosis =
            read_optional_json_file(&project_dir.join(".tofu/paper_panel_review.json"))
                .and_then(|v| serde_json::from_value::<MultiModelPanelReceipt>(v).ok())
                .and_then(|prev_rec| {
                    iteration::diagnose_strategic_pivot(&prev_rec, &ledger, true, true, true, false)
                });
        let rebuild_contract = json!({
            "archived_generation": gen,
            "new_generation": gen + 1,
            "venue": venue,
            "new_direction_hypothesis": pm.new_direction_hypothesis,
            "surviving_verified_facts": pm.surviving_verified_facts,
            "killed_claims": pm.killed_claims,
            "why_failed": pm.why_failed,
            "strategic_pivot_diagnosis": prior_pivot_diagnosis,
            "exemplar_craft_targets": exemplar_dossier["craft_targets"],
            "four_figure_categories": exemplar_dossier["four_figure_categories"],
            "from_scratch_checklist": [
                "Run paper_novelty_audit + 7-pillar paper_audit(action='pre_writing_gate') (verifying current-generation models/datasets, non-inert headline mechanism, and iso-cost accounting) BEFORE drafting prose",
                "If formal theorems/propositions exist, run paper_audit(action='verify_proofs') to eliminate counterexamples and theory-to-algorithm gaps BEFORE spending full panel rounds",
                "Design 4-category pure-vector figures via paper_figure(action='workshop'|'compose_figure'|'render_html') with real LaTeX {{MATH:...}} (zero SaaS KPI cards, zero Unicode math hacks, zero fake qualitative axes)",
                "Lock source metrics via paper_audit(action='lock_metrics'), write Abstract LAST (<=215 printed words, <=4 headline numbers, 0 \\textbf/\\texttt/p-values), and write analytical Experiments prose with clean booktabs tables",
                "Verify every main-body figure with paper_figure(action='inspect') + visual_audit, clear paper_audit (ready_for_submission=true), and re-run paper_panel_review"
            ]
        });
        let _ = write_json_atomic(
            &archive_dir.join("rebuild_contract.json"),
            &rebuild_contract,
        );
        let _ = write_json_atomic(
            &project_dir.join(".tofu/paper_exemplar_dossier.json"),
            &exemplar_dossier,
        );
        ledger.record_restart(pm.clone());
        save_ledger(&project_dir, &ledger)?;
        // Reset the live issue ledger for Generation N+1 (previous generation's ledger was archived in `gen_<N>/issue_ledger.json`).
        let fresh_issue_ledger = PaperIssueLedger::new(&manuscript_rel);
        let _ = write_json_atomic(
            &project_dir.join(".tofu/issue_ledger.json"),
            &serde_json::to_value(&fresh_issue_ledger).unwrap_or(Value::Null),
        );
        save_panel_review_snapshot(&project_dir);
        return Ok(json!({
            "ok": true,
            "action": action,
            "archived_generation": gen,
            "new_generation": ledger.current_generation,
            "archive_path": archive_rel,
            "post_mortem": pm,
            "rebuild_contract": rebuild_contract,
            "next_step_hint": "Previous generation is safely archived with `rebuild_contract.json` and refreshed `.tofu/paper_exemplar_dossier.json`. Start Generation N+1 cleanly: run `paper_novelty_audit`, design all 4 figure categories via `paper_figure(action='compose_figure'|'render_html')` with real Computer Modern `{{MATH:...}}` (NEVER SaaS KPI cards or AI clipart), draft crisp non-report prose, clear `paper_audit`, and re-run `paper_panel_review`."
        })
        .to_string());
    }

    // Optional action: `blind_figure_check` — Dual-Channel Independent Multi-Model Visual Jury
    // (Channel 1: 15-second caption-free comprehension + aesthetic craft; Channel 2: paper-grounded
    // scientific faithfulness + Qiguang Chen / custom exemplar parity), persisting tamper-proof
    // SHA-256 receipts in `.tofu/figure_visual_audits.json` and mirroring `.tofu/blind_figure_audit.json`.
    if action == "blind_figure_check" {
        let fig_paths = extract_included_figure_paths(&project_dir, &main_tex);
        if fig_paths.is_empty() {
            return Err(
                "no \\includegraphics figures found to run dual-channel visual figure audit"
                    .to_string(),
            );
        }
        let expanded_tex = assemble_expanded_tex(&project_dir, &main_tex);
        let excerpt = if expanded_tex.trim().len() >= 200 {
            build_figure_grounded_excerpt(&expanded_tex)
        } else {
            let full_text =
                extract_manuscript_full_text(&project_dir, &main_tex, pdf_path.as_deref());
            take_bounded_chars(&full_text, 28_000)
        };
        let report = super::paper_figure_workshop::run_manuscript_visual_figure_audit(
            ctx,
            &project_dir,
            &main_tex,
            &fig_paths,
            &excerpt,
            args,
        )?;
        return Ok(report.to_string());
    }

    // action == "review"
    let pdf = pdf_path.ok_or_else(|| {
        format!(
            "paper_panel_review requires a compiled PDF inside {} (run `paper_compile` first so independent reviewers judge the actual rendered manuscript)",
            rel_display(ctx.workspace, &project_dir)
        )
    })?;
    let pdf_sha256 = sha256_file_hex(&pdf)
        .ok_or_else(|| format!("failed to hash compiled PDF {}", pdf.display()))?;
    // Short-circuit duplicate reviews on byte-identical PDFs unless `force: true` or new author rebuttal responses are supplied.
    let force_review = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let has_new_responses = args
        .get("responses")
        .and_then(Value::as_object)
        .is_some_and(|m| !m.is_empty());
    let review_key =
        super::paper_reuse::panel_key(ctx.owner_user_id, ctx.tenant_id, &venue, args, &pdf_sha256);
    if !force_review && !has_new_responses {
        if let Some(prev_val) =
            read_optional_json_file(&project_dir.join(".tofu/paper_panel_review.json"))
                .filter(|v| v["request_sha256"].as_str() == Some(review_key.as_str()))
        {
            if let Ok(prev_rec) = serde_json::from_value::<MultiModelPanelReceipt>(prev_val) {
                if prev_rec.pdf_sha256.eq_ignore_ascii_case(&pdf_sha256)
                    && prev_rec.unbiased_multi_model
                {
                    let ledger = load_or_init_ledger(&project_dir, &manuscript_rel, &venue);
                    return Ok(json!({
                        "ok": true,
                        "unchanged_pdf_short_circuit": true,
                        "accepted_ccfa": prev_rec.accepted_ccfa,
                        "unbiased_multi_model": prev_rec.unbiased_multi_model,
                        "consensus_decision": prev_rec.consensus_decision,
                        "ac_venue_overall": prev_rec.ac_venue_overall,
                        "mean_venue_overall": prev_rec.mean_venue_overall,
                        "scale_max": prev_rec.acceptance_bar.scale_max,
                        "next_action": prev_rec.next_action,
                        "rollback_stage": prev_rec.rollback_stage,
                        "strategic_pivot_diagnosis": prev_rec.strategic_pivot_diagnosis,
                        "generation": ledger.current_generation,
                        "generation_stalled": ledger.current_generation_stalled(),
                        "receipt_path": rel_display(ctx.workspace, &project_dir.join(".tofu/paper_panel_review.json")),
                        "receipt": prev_rec,
                        "hint": "Compiled PDF bytes are identical to the existing verified panel receipt; edit and recompile the manuscript before re-paneling (or pass force=true to resample)."
                    })
                    .to_string());
                }
            }
        }
    }
    let full_text = extract_manuscript_full_text(&project_dir, &main_tex, Some(&pdf));
    if full_text.trim().len() < 200 {
        return Err("extracted manuscript text is too short to review (< 200 chars)".to_string());
    }
    let prompt_text = take_bounded_chars(&full_text, MAX_MANUSCRIPT_PROMPT_CHARS);

    // Auto-render ALL main-body pages (up to 9 pages across 2x2 sheets) + up to 8 main-body figures.
    // Retain `_tmp_dir` inside `vision_bundle` so local_cli reviewers/SAC also inspect real PNGs.
    let vision_bundle = collect_manuscript_vision_images(&project_dir, &main_tex, &pdf);
    let vision_images = &vision_bundle.images;
    let vision_image_paths = &vision_bundle.image_paths;
    let page_sheets_attached = vision_bundle.page_sheets_attached;

    // Load external evidence receipts (novelty audit + figure audit) and compute deterministic
    // CCF-A section-anatomy, publication craft, figure coverage/style, and appendix telemetry.
    let novelty_receipt =
        read_optional_json_file(&project_dir.join(".tofu/paper_novelty_audit.json"));
    let figure_receipt = read_optional_json_file(&project_dir.join(".tofu/figure_audits.json"));
    let assembled_full_tex = assemble_expanded_tex(&project_dir, &main_tex);
    let publication_craft_audit = exemplar_study::audit_publication_craft(&assembled_full_tex);

    // Verify SHA-256 figure audit receipts AND check every main-body `\includegraphics` is covered.
    let receipt_store = figure_audit_receipt::load_receipt_store(&project_dir);
    let mut verified_fig_inputs: Vec<(String, FigureAuditInput)> = Vec::new();
    let mut verified_fig_paths: HashSet<String> = HashSet::new();
    for entry in receipt_store.entries.values() {
        if let Some(verified) = figure_audit_receipt::verified_receipt_for_asset_unbound(
            &receipt_store,
            &project_dir,
            &entry.asset_rel_path,
        ) {
            verified_fig_paths.insert(verified.asset_rel_path.replace('\\', "/"));
            let name = verified
                .figure_label
                .clone()
                .unwrap_or_else(|| verified.asset_rel_path.clone());
            verified_fig_inputs.push((name, verified.to_audit_input()));
        }
    }
    let main_body_graphics = extract_main_body_graphic_paths(&project_dir, &main_tex);
    let mut unverified_main_body_figures: Vec<String> = Vec::new();
    for rel_graphic in &main_body_graphics {
        let norm = rel_graphic.trim_start_matches("./");
        let is_verified = verified_fig_paths.iter().any(|v| {
            let vn = v.trim_start_matches("./");
            vn == norm || vn.ends_with(&format!("/{norm}")) || norm.ends_with(&format!("/{vn}"))
        });
        if !is_verified {
            unverified_main_body_figures.push(rel_graphic.clone());
        }
    }
    let figure_style_audit = if !verified_fig_inputs.is_empty() {
        Some(figure_depth_audit::audit_figures_with_style(
            &verified_fig_inputs,
        ))
    } else {
        None
    };
    // Autonomous Dual-Channel Visual Jury coverage check (`.tofu/figure_visual_audits.json`):
    // If any main-body graphic lacks a fresh SHA-256-verified visual audit receipt, automatically
    // run the dual-channel multi-model visual jury inline (zero human intervention) so reviewers
    // and the acceptance gate always enforce blind comprehension + aesthetic craft + faithfulness + exemplar parity!
    let auto_visual_audit = args
        .get("auto_visual_figure_audit")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut figure_visual_audit_coverage =
        figure_visual_audit_receipt::audit_main_body_visual_receipts(
            &project_dir,
            &main_body_graphics,
            false,
        );
    if auto_visual_audit
        && !main_body_graphics.is_empty()
        && !figure_visual_audit_coverage
            .missing_or_stale_figures
            .is_empty()
    {
        let missing_paths: Vec<PathBuf> = figure_visual_audit_coverage
            .missing_or_stale_figures
            .iter()
            .filter_map(|rel| {
                let p = project_dir.join(rel);
                p.is_file().then_some(p)
            })
            .collect();
        if !missing_paths.is_empty() {
            let excerpt = if assembled_full_tex.trim().len() >= 200 {
                build_figure_grounded_excerpt(&assembled_full_tex)
            } else {
                take_bounded_chars(&full_text, 28_000)
            };
            let _ = super::paper_figure_workshop::run_manuscript_visual_figure_audit(
                ctx,
                &project_dir,
                &main_tex,
                &missing_paths,
                &excerpt,
                args,
            );
            figure_visual_audit_coverage =
                figure_visual_audit_receipt::audit_main_body_visual_receipts(
                    &project_dir,
                    &main_body_graphics,
                    false,
                );
        }
    }
    let main_tex_raw = std::fs::read_to_string(&main_tex).unwrap_or_default();
    let main_rel_local = main_tex
        .strip_prefix(&project_dir)
        .unwrap_or(&main_tex)
        .to_string_lossy()
        .replace('\\', "/");
    let section_sources: Vec<(String, String)> =
        tex_diagnostics::expand_entry_sources(&project_dir, &main_rel_local)
            .map(|(rows, _)| rows.into_iter().map(|(rel, raw, _)| (rel, raw)).collect())
            .unwrap_or_default();
    let aux_raw = std::fs::read_to_string(main_tex.with_extension("aux")).ok();
    let log_raw = std::fs::read_to_string(main_tex.with_extension("log"))
        .or_else(|_| std::fs::read_to_string(project_dir.join("previews/compile.log")))
        .ok();
    let compile_qa = log_raw
        .as_deref()
        .map(|l| research_doc::parse_compile_logs(l, aux_raw.as_deref(), None));
    let paper_type = meta["paper_type"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("long");
    let cat = research_venue::shipped_catalogue();
    let page_limit = research_venue::audit_venue_conformance(
        &venue,
        "submission",
        Some(paper_type),
        &main_tex_raw,
        &section_sources,
        compile_qa.as_ref(),
        Some(&full_text),
        &cat,
    )["page_limit"]
        .as_u64()
        .unwrap_or(8);
    let completeness_audit = paper_depth::audit_manuscript_completeness(
        &venue,
        paper_type,
        page_limit,
        &main_tex_raw,
        &section_sources,
        compile_qa.as_ref(),
        Some(&full_text),
    );
    // Physical PDF geometry & float-physics audit (`pdftotext -bbox-layout`)
    let app_start_p = aux_raw.as_deref().and_then(|aux| {
        let marker = "\\newlabel{tofu-pipeline-appendix-start}{{";
        let idx = aux.find(marker)?;
        let rest = &aux[idx + marker.len()..];
        let sep = rest.find("}{")?;
        let after_sep = &rest[sep + 2..];
        let end = after_sep.find('}')?;
        after_sep[..end].trim().parse::<u32>().ok()
    });
    let pdf_layout_physics = pdf_layout_physics::audit_pdf_file_layout_physics(
        &pdf,
        &venue,
        page_limit as u32,
        completeness_audit.body_pages.map(|p| p as u32),
        app_start_p,
    );
    // Four-way Claim-Metric-Table-Figure-Source reconciliation + Metric Macro Lock check
    let mut fig_pdf_texts: Vec<(String, String)> = Vec::new();
    for rel_g in &main_body_graphics {
        let c = project_dir.join(rel_g);
        let pdf_c = if c.extension().is_some_and(|e| e == "pdf") {
            c
        } else {
            c.with_extension("pdf")
        };
        if pdf_c.is_file() {
            if let Ok(out) = std::process::Command::new("pdftotext")
                .arg(&pdf_c)
                .arg("-")
                .output()
            {
                if out.status.success() {
                    let t = String::from_utf8_lossy(&out.stdout).into_owned();
                    if !t.trim().is_empty() {
                        fig_pdf_texts.push((rel_g.clone(), t));
                    }
                }
            }
        }
    }
    let metrics_lock_check = metric_reconcile::verify_metrics_lock(&project_dir);
    let (panel_source_blobs, _) =
        load_paper_source_blobs(ctx.workspace, &project_dir, args.get("source_files"));
    let four_way_reconcile = metric_reconcile::reconcile_manuscript_four_way(
        &assembled_full_tex,
        &fig_pdf_texts,
        &panel_source_blobs,
        metrics_lock_check.present.then_some(metrics_lock_check),
    );
    let proof_audit_coverage =
        proof_audit::evaluate_proof_audit_receipt(&project_dir, &assembled_full_tex);
    // Top-5 Concurrent Novelty Delta Matrix & Model/Dataset Frontier Currency Audit
    let novelty_delta_matrix = novelty_receipt
        .as_ref()
        .map(|nov| pre_writing_gate::build_novelty_delta_matrix(nov, &assembled_full_tex, 5));
    let panel_target_year =
        pre_writing_gate::infer_target_year(&venue, meta["venue_year"].as_u64().map(|y| y as u32));
    let pre_writing_readiness = pre_writing_gate::audit_pre_writing_readiness(
        pre_writing_gate::discover_pre_writing_evidence(
            &project_dir,
            &venue,
            panel_target_year,
            &assembled_full_tex,
        ),
    );
    // Diff-Bound Rebuttal & Persistent Issue Ledger (`.tofu/issue_ledger.json`)
    let mut issue_ledger = load_or_init_issue_ledger(&project_dir, &manuscript_rel);
    if let Some(resp_obj) = args.get("responses").and_then(Value::as_object) {
        let mut resp_map = BTreeMap::new();
        for (k, v) in resp_obj {
            if let Some(s) = v.as_str() {
                resp_map.insert(k.clone(), s.to_string());
            }
        }
        issue_ledger.record_author_responses(&resp_map);
    }
    let git_diff_stat = if !issue_ledger.open_issues().is_empty() {
        capture_git_diff_stat(&project_dir)
    } else {
        String::new()
    };
    let (rebuttal_prompt_block, presented_issue_ids) =
        issue_ledger.format_rebuttal_prompt_block_with_ids(&git_diff_stat);

    let mut evidence_context = String::new();
    evidence_context.push('\n');
    evidence_context.push_str(&exemplar_study::format_reviewer_exemplar_anchor(&venue));
    evidence_context.push('\n');
    if let Some(ref phys) = pdf_layout_physics {
        if phys.active {
            let s = serde_json::to_string(phys).unwrap_or_default();
            evidence_context
                .push_str("\n--- DETERMINISTIC PDF PHYSICAL LAYOUT & FLOAT PHYSICS AUDIT ---\n");
            evidence_context.push_str(&take_bounded_chars(&s, 2_500));
        }
    }
    {
        let s = serde_json::to_string(&four_way_reconcile).unwrap_or_default();
        evidence_context.push_str(
            "\n--- DETERMINISTIC FOUR-WAY METRIC RECONCILIATION (Abstract <-> Body <-> Tables <-> Figures <-> Source JSONs) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 2_500));
    }
    if proof_audit_coverage.active {
        let s = serde_json::to_string(&proof_audit_coverage).unwrap_or_default();
        evidence_context.push_str(
            "\n--- ADVERSARIAL FORMAL THEOREM & PROOF AUDIT RECEIPT (.tofu/proof_audit.json) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 3_000));
    }
    {
        let s = serde_json::to_string(&pre_writing_readiness.evidence.scientific_bar)
            .unwrap_or_default();
        evidence_context.push_str(
            "\n--- DETERMINISTIC SCIENTIFIC BAR AUDIT (Causal Mechanism Isolation, Iso-Cost Honesty, Baseline Fidelity) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 2_500));
    }
    if let Some(ref ndm) = novelty_delta_matrix {
        if ndm.active {
            evidence_context.push_str(
                "\n--- TOP-5 CONCURRENT NOVELTY DELTA MATRIX (Check explicit contrast in Related Work) ---\n",
            );
            evidence_context.push_str(&take_bounded_chars(&ndm.markdown_table, 2_500));
        }
    }
    {
        let s = serde_json::to_string(&json!({
            "reference_year": pre_writing_readiness.evidence.currency.reference_year,
            "currency_passed": pre_writing_readiness.currency_blocking_gaps.is_empty(),
            "currency_blocking_gaps": pre_writing_readiness.currency_blocking_gaps,
            "detected_models": pre_writing_readiness.evidence.currency.detected_models,
            "detected_benchmarks": pre_writing_readiness.evidence.currency.detected_benchmarks,
            "recommended_model_upgrades": pre_writing_readiness.evidence.currency.recommended_model_upgrades,
            "recommended_benchmark_additions": pre_writing_readiness.evidence.currency.recommended_benchmark_additions,
            "peer_frontier": pre_writing_readiness.evidence.currency.peer_frontier,
        }))
        .unwrap_or_default();
        evidence_context.push_str(
            "\n--- DETERMINISTIC MODEL & DATASET FRONTIER CURRENCY AUDIT (Check against recent peer papers & current-generation same-scale releases) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 3_500));
    }
    {
        let s = serde_json::to_string(&publication_craft_audit).unwrap_or_default();
        evidence_context.push_str(
            "\n--- DETERMINISTIC 22-PAPER BEST/ORAL PUBLICATION CRAFT AUDIT (Abstract, Prose Density, Tables, Spacing, Wide Figures) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 4_000));
    }
    if !unverified_main_body_figures.is_empty() {
        evidence_context
            .push_str("\n--- UNVERIFIED MAIN-BODY FIGURES (MISSING SHA-256 AUDIT RECEIPT) ---\n");
        evidence_context.push_str(&unverified_main_body_figures.join(", "));
    }
    if let Some(ref fsa) = figure_style_audit {
        let s = serde_json::to_string(fsa).unwrap_or_default();
        evidence_context.push_str("\n--- DETERMINISTIC FIGURE STYLE & ANTI-AI-SLOP AUDIT ---\n");
        evidence_context.push_str(&take_bounded_chars(&s, 3_500));
    }
    if figure_visual_audit_coverage.total_main_body_figures > 0 {
        let s = serde_json::to_string(&figure_visual_audit_coverage).unwrap_or_default();
        evidence_context.push_str(
            "\n--- DUAL-CHANNEL INDEPENDENT VISUAL JURY AUDIT (Blind 15s + Aesthetics + Faithfulness + Exemplar Parity) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 3_500));
    }
    if completeness_audit.active {
        let s = serde_json::to_string(&completeness_audit).unwrap_or_default();
        evidence_context.push_str(
            "\n--- DETERMINISTIC BODY-FILL, LIMITATIONS, SECTION-ANATOMY & APPENDIX TELEMETRY (vs. 30 CCF-A Best Papers) ---\n",
        );
        evidence_context.push_str(&take_bounded_chars(&s, 4_500));
    }
    if let Some(ref nov) = novelty_receipt {
        let degraded = nov["retrieval_degraded"].as_bool().unwrap_or(false);
        let neighbor_cnt = nov["retrieved_neighbor_count"].as_u64().unwrap_or(0);
        if !degraded && neighbor_cnt > 0 {
            let s = serde_json::to_string(nov).unwrap_or_default();
            evidence_context.push_str("\n--- EXTERNAL NOVELTY & SURVEY AUDIT RECEIPT ---\n");
            evidence_context.push_str(&take_bounded_chars(&s, 5_000));
        }
    }
    if let Some(ref fig) = figure_receipt {
        let s = serde_json::to_string(fig).unwrap_or_default();
        evidence_context.push_str("\n--- MEASURED FIGURE QUALITY RECEIPTS ---\n");
        evidence_context.push_str(&take_bounded_chars(&s, 3_500));
    }

    let requested_models = parse_requested_models_with_single(args);
    let excluded_models = parse_excluded_model_set(args);
    let explicit_ac_model = parse_explicit_ac_model(args);
    let has_explicit_models = requested_models.iter().any(|m| !m.trim().is_empty());
    let panel_size = args
        .get("panel_size")
        .and_then(Value::as_u64)
        .unwrap_or(3)
        .clamp(2, 5) as usize;
    let resolver = build_resolver(ctx)?;
    let pool_limit = if has_explicit_models {
        requested_models.len()
    } else {
        (panel_size * 5).clamp(16, 24)
    };
    let mut candidates = resolver
        .resolve_diverse_review_panel_routes_with_health(
            ctx.owner_user_id,
            ctx.tenant_id,
            ctx.current_model,
            &requested_models,
            pool_limit,
            ctx.circuit_breaker.map(Arc::as_ref),
        )
        .unwrap_or_default();
    candidates.retain(|(m_id, _, _)| !model_is_excluded(m_id, &excluded_models));
    let mut local_cli_candidates = discover_local_cli_panel_candidates(
        ctx,
        ctx.current_model,
        &requested_models,
        (panel_size * 3).max(6),
    );
    local_cli_candidates.retain(|c| !model_is_excluded(&c.model_id, &excluded_models));
    if candidates.is_empty() && local_cli_candidates.is_empty() {
        if has_explicit_models {
            return Err(format!(
                "none of the explicitly requested paper_panel_review models ({}) have an authorized HTTP or local_cli route",
                requested_models.join(", ")
            ));
        }
        return Err(
            "no authorized HTTP or local_cli chat models available for paper_panel_review"
                .to_string(),
        );
    }

    let bar = iteration::venue_acceptance_bar(&venue);
    let reviewer_roles = [
        (
            "novelty_and_survey_specialist",
            "mechanism-level novelty vs closest concurrent/prior work, literature survey comprehensiveness, positioning fairness, and whether the contribution clears a CCF-A main-conference bar rather than an incremental or bug-report paper",
        ),
        (
            "soundness_and_experiments_specialist",
            "mathematical/algorithmic rigor, experimental validity, current-generation model & benchmark currency vs recent 12-18 month peers (rejecting superseded 2+ year-old backbones like Gemma-2/Qwen2.5/Llama-3.1 or legacy-only pre-2023 datasets when newer same-size open-weight models and modern peer benchmarks exist), contemporary baselines, distinguishing ablations, statistical uncertainty, claim-to-evidence discipline, and depth of error/mechanism analysis",
        ),
        (
            "clarity_and_visuals_specialist",
            "narrative arc, abstract conciseness (no walls of audit-log/notebook prose), figure richness, intuition and standalone clarity, table design, typography, layout hygiene, and venue compliance",
        ),
    ];

    let owner_id = ctx.owner_user_id;
    let conv_id = ctx.conversation_id;
    let data_root = ctx.data_root;
    let oauth_mgr = ctx.oauth_manager;
    let circuit_breaker = ctx.circuit_breaker;
    let cancel = ctx.cancel;
    let requested_set: HashSet<String> = requested_models
        .iter()
        .map(|m| m.trim().to_ascii_lowercase())
        .filter(|m| !m.is_empty())
        .collect();
    let build_reviewer_prompts = |role_focus: &str| -> (String, String) {
        let sys_prompt = format!(
            "You are an impartial, rigorous, double-blind CCF-A Program Committee reviewer for {venue_name} ({scale_desc}), focusing especially on {role_focus} while scoring ALL 7 dimensions honestly.\n\
             CALIBRATION: Top CCF-A venues accept ~20-26% of submissions. Never inflate scores out of politeness. Penalize heavily: weak/incremental/scooped novelty, missing key literature or contemporary baselines, superseded legacy main-experiment backbones or legacy-only datasets (check the MODEL & DATASET FRONTIER CURRENCY AUDIT above), experiment-report or audit-log writing (bloated >261-word or >12-number abstracts, \\textbf/\\texttt/p-value clutter in the abstract, AI-style excessive inline \\textbf{{}} scattered through body prose outside \\paragraph/table/item lead-ins, wall-to-wall numeric recitation prose >12 nums/100w or >22/100w in Experiments, repeated numeric-range slogans across sections, crushed (1)(2)(3)+(i)(ii)(iii) conclusion lists, spacing cramming hacks like \\textfloatsep < 8pt or \\arraystretch < 0.90, slash-crammed microscopic \\scriptsize tables with mid-table schema switches, or dizzying 4-decimal numeric spam like `.3786`/`.4119` when 2 decimal places already distinguish every arm cleanly), unsupported claims, or shallow analysis.\n\
             MODEL & DATASET CURRENCY BAR (CRITICAL — CURRENT YEAR IS {cur_yr}, TARGET VENUE YEAR IS {tgt_yr}): Check EVERY model backbone and benchmark in the Experiments section against recent peer papers and current-generation open-weight releases at the same parameter tier. Score `experimental_rigor <= 5`, raise a `major_weakness` (or `fatal_flaw` when ALL main backbones are superseded), and set `recommended_action: \"run_experiments_or_deep_analysis\"` if the paper relies solely on superseded legacy models (e.g., Gemma-2, Qwen2.5, Llama-3.1, Mistral-7B-v0.1-v0.3, GPT-3.5/4o-2024 when newer same-size families such as Qwen3/Qwen3.5, Gemma-3/Gemma-4, Ministral-3, Olmo-3, Llama-4, Phi-4 exist) OR exclusively legacy pre-2023 datasets (e.g., only HotpotQA/MuSiQue/GSM8K/SQuAD/HumanEval) without pairing at least one contemporary 2024–{cur_yr} peer benchmark.\n\
             VISUAL & FIGURE BAR (CRITICAL — INSPECT EVERY ATTACHED PAGE SHEET & FIGURE IMAGE DIRECTLY): Compare every attached page and figure against 22 crawled ICML/NeurIPS/ICLR/ACL Best/Outstanding/Oral papers. Score `figures_and_visual_clarity <= 5` and flag `major_weaknesses` + `recommended_action: \"upgrade_figures_and_visuals\"` if ANY figure: (1) looks like an AI-generated SaaS/Tailwind web dashboard, translucent pastel rounded-box mosaic (浅底透明框 such as `#EFF6FF`/`#FEF2F2`/`#FFFBEB`/`#F0FDFA`), rainbow >2-accent color scheme, ugly blocky neon matplotlib bar charts instead of authentic LaTeX pgfplots/TikZ typography, colored pill/KPI card stack, `✓`/`✗` check/cross emojis, or 3D AI clipart/cartoons instead of a restrained, publication-grade pure-white + neutral-hairline + 1-to-2-accent vector schematic or authentic LaTeX pgfplots data plot; (2) uses raw Unicode/ASCII math hacks (`≥`, `≤`, `→`, `−`, `O(1)`, `g=.`, `R_tot`, `||g||`, `Pcon`) instead of real LaTeX Computer Modern typography, or draws fake qualitative axes (`Lo`..`Hi`, `Low`..`High`, `High-budget`); (3) has misaligned/floating arrowheads pointing into empty space, arrows stabbing into text/boxes or slicing through curves, colliding/overlapping markers or labels, uncalibrated `[0,1]` rate axes, or `figure*` squeezed below `0.85\\textwidth`; or (4) fails the 15-second cover-the-caption comprehension test across its intended category (Problem/Motivation, Mechanism Explainer, Method Architecture, or Result Chart).\n\
             SECTION-BY-SECTION HIGH-SCORING CCF-A ANATOMY BAR (CRITICAL — CHECK DETERMINISTIC TELEMETRY ABOVE): Evaluate EVERY section against accepted CCF-A Oral/Best Papers (median 5,502 body words, Intro ~630w, Related Work ~555w with deep mechanism taxonomy, Method ~1,800w, Experiments+Analysis ~1,720w, concise Limitations <=280w ICML / <=360w ACL, and rich >=4-page Appendix). Penalize `writing_and_layout` and relevant `section_audits` <= 5 and list `major_weaknesses` if: (1) main body fails to fill the full venue page limit (leaving unused pages or >35% empty space on the last body page); (2) Limitations is bloated or placed inside ACL's 8-page main body to pad space; (3) Related Work is thin (<320w or <8 citations without mechanism contrast); or (4) Appendix is skeletal (<4 pages, <3 sections, or missing proofs/reproducibility/extended per-seed tables/qualitative failure traces).\n\
             Return ONLY one raw JSON object with this exact schema:\n\
             {{\n\
               \"venue_overall\": number ({smin}..={smax}, step {sstep}),\n\
               \"confidence\": number (1..=5),\n\
               \"decision\": \"strong_accept|accept|weak_accept|borderline_accept|borderline_reject|weak_reject|reject|strong_reject\",\n\
               \"novelty_verdict\": \"breakthrough|solid_advance|incremental|already_done|fatally_flawed\",\n\
               \"dimensions\": {{\n\
                 \"novelty_and_thesis\": number (1..=10),\n\
                 \"literature_and_positioning\": number (1..=10),\n\
                 \"technical_soundness\": number (1..=10),\n\
                 \"experimental_rigor\": number (1..=10),\n\
                 \"analysis_and_insight\": number (1..=10),\n\
                 \"figures_and_visual_clarity\": number (1..=10),\n\
                 \"writing_and_layout\": number (1..=10)\n\
               }},\n\
               \"section_audits\": {{\n\
                 \"abstract\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"introduction\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"related_work\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"method_and_theory\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"experiments_and_results\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"analysis_and_ablations\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"limitations_and_conclusion\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}},\n\
                 \"appendix\": {{\"score\": number (1..=10), \"benchmark_gap\": string, \"actionable_fix\": string}}\n\
               }},\n\
               \"summary\": string,\n\
               \"strengths\": [string],\n\
               \"fatal_flaws\": [string],\n\
               \"major_weaknesses\": [string],\n\
               \"minor_weaknesses\": [string],\n\
               \"missing_references\": [string],\n\
               \"issue_resolutions\": [{{\"id\": \"ISS-001\", \"status\": \"resolved|partially_resolved|unresolved_cosmetic\", \"evidence_note\": string}}],\n\
               \"recommended_action\": \"accept_ready|polish_writing_and_layout|upgrade_figures_and_visuals|expand_survey_and_positioning|run_experiments_or_deep_analysis|reframe_novelty_and_method|restart_from_scratch\"\n\
             }}",
            venue_name = bar.display_name,
            scale_desc = bar.scale_description,
            smin = bar.scale_min,
            smax = bar.scale_max,
            sstep = bar.scale_step,
            cur_yr = pre_writing_readiness.evidence.currency.reference_year,
            tgt_yr = panel_target_year,
        );
        let user_prompt = format!(
            "Target Venue: {venue} ({})\nManuscript Path: {manuscript_rel}\n\n--- MANUSCRIPT TEXT ---\n{prompt_text}\n{evidence_context}{rebuttal_prompt_block}",
            bar.display_name
        );
        (sys_prompt, user_prompt)
    };
    let parse_reviewer_verdict = |slot_idx: usize,
                                  model_id: &str,
                                  family: &str,
                                  provider_id: Option<String>,
                                  parsed: Value,
                                  used_vision: bool|
     -> (PanelReviewerVerdict, Vec<IssueResolutionVerdict>) {
        let (role_name, _) = reviewer_roles[slot_idx % reviewer_roles.len()];
        let venue_overall = parsed["venue_overall"]
            .as_f64()
            .or_else(|| parsed["overall"].as_f64())
            .unwrap_or(bar.scale_min)
            .clamp(bar.scale_min, bar.scale_max);
        let raw_dec = parsed["decision"].as_str();
        let decision = iteration::normalize_ccfa_decision(raw_dec)
            .unwrap_or_else(|| iteration::decision_from_venue_score(&venue, venue_overall))
            .to_string();
        let fallback_10 = ((venue_overall / bar.scale_max.max(1.0)) * 10.0).clamp(1.0, 10.0);
        let dims = parse_dimensions(parsed.get("dimensions"), fallback_10);
        let mut section_audits: BTreeMap<String, SectionAuditScore> = BTreeMap::new();
        if let Some(obj) = parsed.get("section_audits").and_then(Value::as_object) {
            for (k, v) in obj {
                let key = k.trim().to_ascii_lowercase();
                if key.is_empty() {
                    continue;
                }
                let score = v
                    .get("score")
                    .and_then(Value::as_f64)
                    .filter(|s| s.is_finite())
                    .map(|s| s.clamp(1.0, 10.0))
                    .unwrap_or(fallback_10);
                section_audits.insert(
                    key,
                    SectionAuditScore {
                        score,
                        benchmark_gap: v
                            .get("benchmark_gap")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                        actionable_fix: v
                            .get("actionable_fix")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string(),
                    },
                );
            }
        }
        let novelty_verdict =
            NoveltyVerdict::parse(parsed["novelty_verdict"].as_str().unwrap_or("incremental"));
        let resolutions = parse_issue_resolutions(parsed.get("issue_resolutions"));
        let verdict = PanelReviewerVerdict {
            reviewer_id: format!("R{}", slot_idx + 1),
            role: role_name.to_string(),
            model_id: model_id.to_string(),
            creator_family: family.to_string(),
            provider_id,
            vision_inspected: used_vision,
            venue_overall,
            confidence: parsed["confidence"].as_f64().unwrap_or(4.0).clamp(1.0, 5.0),
            decision,
            novelty_verdict,
            dimensions: dims,
            section_audits,
            strengths: parse_string_vec(parsed.get("strengths")),
            fatal_flaws: parse_string_vec(parsed.get("fatal_flaws")),
            major_weaknesses: parse_string_vec(parsed.get("major_weaknesses")),
            minor_weaknesses: parse_string_vec(parsed.get("minor_weaknesses")),
            missing_references: parse_string_vec(parsed.get("missing_references")),
            recommended_action: parsed["recommended_action"]
                .as_str()
                .and_then(IterationAction::parse),
            summary: parsed["summary"].as_str().unwrap_or("").trim().to_string(),
        };
        (verdict, resolutions)
    };
    let invoke_one_reviewer = |slot_idx: usize,
                               model_id: &str,
                               family: &str,
                               routes: &[ResolvedProviderRoute],
                               selection_reason: &str|
     -> Result<
        (PanelReviewerVerdict, Vec<IssueResolutionVerdict>),
        String,
    > {
        let (_, role_focus) = reviewer_roles[slot_idx % reviewer_roles.len()];
        let (sys_prompt, user_prompt) = build_reviewer_prompts(role_focus);
        let (parsed, used_vision) = call_resolved_model_json(
            owner_id,
            data_root,
            oauth_mgr,
            circuit_breaker,
            conv_id,
            "paper_panel_review:reviewer",
            selection_reason,
            model_id,
            routes,
            &sys_prompt,
            &user_prompt,
            vision_images,
            PANEL_REVIEW_MAX_TOKENS,
            cancel,
        )?;
        let (verdict, resolutions) = parse_reviewer_verdict(
            slot_idx,
            model_id,
            family,
            routes.first().map(|r| r.provider_id.clone()),
            parsed,
            used_vision,
        );
        if is_missing_manuscript_placeholder(&verdict) {
            return Err(format!(
                    "model '{model_id}' returned missing-manuscript placeholder instead of reviewing the prompt"
                ));
        }
        Ok((verdict, resolutions))
    };

    let initial_count = panel_size.min(candidates.len());
    // Run the initial diverse HTTP reviewer batch in parallel.
    let initial_results: Vec<(
        usize,
        Result<(PanelReviewerVerdict, Vec<IssueResolutionVerdict>), String>,
    )> = std::thread::scope(|scope| {
        let handles: Vec<_> = candidates
            .iter()
            .take(initial_count)
            .enumerate()
            .map(|(idx, (model_id, family, routes))| {
                let invoke_ref = &invoke_one_reviewer;
                let reason = if requested_set.contains(&model_id.to_ascii_lowercase()) {
                    "explicit_requested"
                } else {
                    "auto_diverse_panel"
                };
                scope.spawn(move || (idx, invoke_ref(idx, model_id, family, routes, reason)))
            })
            .collect();
        handles
            .into_iter()
            .enumerate()
            .map(|(idx, h)| {
                h.join()
                    .unwrap_or_else(|_| (idx, Err("reviewer worker thread panicked".to_string())))
            })
            .collect()
    });

    let mut reviewers: Vec<PanelReviewerVerdict> = Vec::new();
    let mut all_issue_resolutions: Vec<IssueResolutionVerdict> = Vec::new();
    let mut failed_slots: Vec<usize> = Vec::new();
    let mut reviewer_errors: Vec<String> = Vec::new();
    let mut tried_models: HashSet<String> = HashSet::new();
    for (model_id, _, _) in candidates.iter().take(initial_count) {
        tried_models.insert(model_id.to_ascii_lowercase());
    }
    for (slot_idx, res) in initial_results {
        match res {
            Ok((verdict, resolutions)) => {
                reviewers.push(verdict);
                all_issue_resolutions.extend(resolutions);
            }
            Err(e) => {
                failed_slots.push(slot_idx);
                reviewer_errors.push(e);
            }
        }
    }
    for extra_slot in initial_count..panel_size {
        failed_slots.push(extra_slot);
    }

    // Failover 1: try remaining authorized HTTP candidates.
    let mut still_failed_slots: Vec<usize> = Vec::new();
    let mut cursor = initial_count;
    for slot_idx in failed_slots {
        let mut recovered = false;
        while cursor < candidates.len() {
            let (model_id, family, routes) = &candidates[cursor];
            cursor += 1;
            if !tried_models.insert(model_id.to_ascii_lowercase()) {
                continue;
            }
            let reason = if requested_set.contains(&model_id.to_ascii_lowercase()) {
                "explicit_requested_failover"
            } else {
                "auto_diverse_failover"
            };
            match invoke_one_reviewer(slot_idx, model_id, family, routes, reason) {
                Ok((verdict, resolutions)) => {
                    reviewers.push(verdict);
                    all_issue_resolutions.extend(resolutions);
                    recovered = true;
                    break;
                }
                Err(e) => reviewer_errors.push(format!("{model_id}: {e}")),
            }
        }
        if !recovered {
            still_failed_slots.push(slot_idx);
        }
    }

    // Failover 2: cross-runtime `local_cli` ACP fallback (e.g. local_cli:antigravity, local_cli:opencode)
    // when HTTP API channels are quota-exhausted (429) or unavailable.
    let mut cli_cursor = 0usize;
    let mut healthy_cli_candidates: Vec<LocalCliCandidate> = Vec::new();
    if !still_failed_slots.is_empty() && !local_cli_candidates.is_empty() {
        for slot_idx in still_failed_slots {
            let (_, role_focus) = reviewer_roles[slot_idx % reviewer_roles.len()];
            let (sys_prompt, user_prompt) = build_reviewer_prompts(role_focus);
            while cli_cursor < local_cli_candidates.len() {
                let cand = &local_cli_candidates[cli_cursor];
                cli_cursor += 1;
                if !tried_models.insert(cand.model_id.to_ascii_lowercase()) {
                    continue;
                }
                match call_local_cli_model_json(
                    ctx.workspace,
                    conv_id,
                    cand,
                    &sys_prompt,
                    &user_prompt,
                    vision_image_paths,
                ) {
                    Ok((parsed, used_vis)) => {
                        let (verdict, resolutions) = parse_reviewer_verdict(
                            slot_idx,
                            &cand.model_id,
                            &cand.creator_family,
                            Some(cand.provider_id.clone()),
                            parsed,
                            used_vis,
                        );
                        if is_missing_manuscript_placeholder(&verdict) {
                            reviewer_errors.push(format!(
                                "{} (local_cli): returned missing-manuscript placeholder",
                                cand.model_id
                            ));
                            continue;
                        }
                        reviewers.push(verdict);
                        all_issue_resolutions.extend(resolutions);
                        healthy_cli_candidates.push(cand.clone());
                        break;
                    }
                    Err(e) => reviewer_errors.push(format!("{} (local_cli): {e}", cand.model_id)),
                }
            }
        }
    }
    if reviewers.is_empty() {
        return Err(format!(
            "all panel reviewer calls (HTTP + local_cli fallback) failed: {}",
            reviewer_errors.join("; ")
        ));
    }

    // Senior Area Chair meta-review: prefer a healthy distinct candidate not already in reviewers,
    // failing over cleanly to any healthy reviewer model if needed.
    let sac_sys = format!(
        "You are the impartial Senior Area Chair (SAC) for {venue_name} ({scale_desc}).\n\
         Synthesize the independent reviewer reports and deterministic structural/craft telemetry below WITHOUT inflating scores. Inspect ALL attached page sheets (Pages 1–9) and figure images directly: verify whether every fatal flaw is substantive, whether novelty clears a CCF-A main-conference bar, whether main-experiment models and datasets are genuinely current against {cur_yr} peers (NEVER accept a paper whose main backbones are exclusively superseded 2+ year-old models like Gemma-2/Qwen2.5/Llama-3.1 or whose benchmarks omit contemporary 2024–{cur_yr} peer suites — route to `run_experiments_or_deep_analysis`), whether figures meet ICML/NeurIPS/ICLR/ACL Best/Oral pure-vector craft standards (rejecting AI-slop SaaS KPI cards, Unicode/ASCII math hacks, fake `Lo`/`Hi` axes, colliding curves/labels, and squeezed `<0.85\\textwidth` `figure*`), whether the Abstract, prose, tables, and spacing avoid experiment-report dumps and cramming hacks (`publication_craft_audit`), AND whether the manuscript satisfies exact body page fill, deep section-by-section quality, and a substantive >=4-page Appendix. Emit section-targeted revision_plan items for any weak section.\n\
         Return ONLY one raw JSON object:\n\
         {{\n\
           \"decision\": \"strong_accept|accept|weak_accept|borderline_accept|borderline_reject|weak_reject|reject|strong_reject\",\n\
           \"venue_overall\": number ({smin}..={smax}),\n\
           \"rationale\": string,\n\
           \"fatal_flaws\": [string],\n\
           \"recommended_action\": \"accept_ready|polish_writing_and_layout|upgrade_figures_and_visuals|expand_survey_and_positioning|run_experiments_or_deep_analysis|reframe_novelty_and_method|restart_from_scratch\",\n\
           \"revision_plan\": [{{\"section\": string, \"target_stage\": \"deliver|render|draft|visuals|evidence|novelty|survey|outline|ideate|restart_from_scratch\", \"action\": string, \"priority\": \"critical|high|medium\"}}]\n\
         }}",
        venue_name = bar.display_name,
        scale_desc = bar.scale_description,
        smin = bar.scale_min,
        smax = bar.scale_max,
        cur_yr = pre_writing_readiness.evidence.currency.reference_year,
    );
    let sac_user = format!(
        "Venue: {venue} ({})\nManuscript: {manuscript_rel}{evidence_context}{rebuttal_prompt_block}\n\nIndependent reviews JSON:\n{}",
        bar.display_name,
        serde_json::to_string_pretty(&reviewers).unwrap_or_default()
    );
    let healthy_reviewer_models: HashSet<String> = reviewers
        .iter()
        .map(|r| r.model_id.to_ascii_lowercase())
        .collect();
    let reviewer_families: HashSet<String> = reviewers
        .iter()
        .map(|r| iteration::infer_creator_family(&r.model_id, Some(&r.creator_family)))
        .collect();
    // Explicitly requested `ac_model` (or `chair_model`) takes strict priority over auto-selection,
    // resolving across BOTH HTTP OAuth/API routes and `local_cli` (e.g., Antigravity / OpenCode).
    let mut explicit_ac_http: Option<(String, String, Vec<ResolvedProviderRoute>)> = None;
    let mut explicit_ac_cli: Option<LocalCliCandidate> = None;
    if let Some(ref ac_req) = explicit_ac_model {
        let req_vec = vec![ac_req.clone()];
        if let Ok(resolved) = resolver.resolve_diverse_review_panel_routes_with_health(
            ctx.owner_user_id,
            ctx.tenant_id,
            None,
            &req_vec,
            1,
            ctx.circuit_breaker.map(Arc::as_ref),
        ) {
            if let Some(found) = resolved.into_iter().next() {
                if !model_is_excluded(&found.0, &excluded_models) {
                    explicit_ac_http = Some(found);
                }
            }
        }
        if explicit_ac_http.is_none() {
            explicit_ac_cli = discover_local_cli_panel_candidates(ctx, None, &req_vec, 1)
                .into_iter()
                .find(|c| !model_is_excluded(&c.model_id, &excluded_models));
        }
    }

    // Resolve an independent SAC pool even when explicit reviewer `models` were supplied,
    // preventing Reviewer 1 from double-voting as Senior Area Chair whenever another
    // authorized model family or distinct model is available.
    let mut sac_pool = candidates.clone();
    if explicit_ac_model.is_none() && has_explicit_models {
        if let Ok(extra) = resolver.resolve_diverse_review_panel_routes_with_health(
            ctx.owner_user_id,
            ctx.tenant_id,
            ctx.current_model,
            &[],
            16,
            ctx.circuit_breaker.map(Arc::as_ref),
        ) {
            for cand in extra {
                if !model_is_excluded(&cand.0, &excluded_models)
                    && !sac_pool.iter().any(|c| c.0.eq_ignore_ascii_case(&cand.0))
                {
                    sac_pool.push(cand);
                }
            }
        }
    }
    let mut sac_cli_pool_all = local_cli_candidates.clone();
    if explicit_ac_model.is_none() && has_explicit_models {
        for cand in discover_local_cli_panel_candidates(ctx, ctx.current_model, &[], 8) {
            if !model_is_excluded(&cand.model_id, &excluded_models)
                && !sac_cli_pool_all
                    .iter()
                    .any(|c| c.model_id.eq_ignore_ascii_case(&cand.model_id))
            {
                sac_cli_pool_all.push(cand);
            }
        }
    }

    let mut sac_order: Vec<(String, String, Vec<ResolvedProviderRoute>, &'static str)> = Vec::new();
    let mut seen_sac_models: HashSet<String> = HashSet::new();
    if let Some((m_id, fam, routes)) = explicit_ac_http {
        seen_sac_models.insert(m_id.to_ascii_lowercase());
        sac_order.push((m_id, fam, routes, "explicit_requested_area_chair"));
    }
    let is_unrequested_speed_premium = |model_id: &str| {
        !requested_set.contains(&model_id.to_ascii_lowercase())
            && tofu_model_routing::creator_identity::is_speed_premium_model_id(model_id)
    };
    // Priority 1: un-tried model from an independent creator family not represented among reviewers.
    for cand in &sac_pool {
        let low = cand.0.to_ascii_lowercase();
        let fam = iteration::infer_creator_family(&cand.0, Some(&cand.1));
        if !tried_models.contains(&low)
            && !reviewer_families.contains(&fam)
            && !is_unrequested_speed_premium(&cand.0)
            && seen_sac_models.insert(low)
        {
            sac_order.push((
                cand.0.clone(),
                cand.1.clone(),
                cand.2.clone(),
                "auto_independent_family_area_chair",
            ));
        }
    }
    // Priority 2: any un-tried distinct model (different from all reviewers).
    for cand in &sac_pool {
        let low = cand.0.to_ascii_lowercase();
        if !tried_models.contains(&low)
            && !is_unrequested_speed_premium(&cand.0)
            && seen_sac_models.insert(low)
        {
            let reason = if requested_set.contains(&cand.0.to_ascii_lowercase()) {
                "explicit_requested_area_chair"
            } else {
                "auto_area_chair"
            };
            sac_order.push((cand.0.clone(), cand.1.clone(), cand.2.clone(), reason));
        }
    }
    // Priority 3: fallback to a healthy reviewer model only if no distinct model succeeded
    // (preferring a later reviewer over R1 to avoid R1 double-anchoring when possible).
    for cand in sac_pool.iter().rev() {
        let low = cand.0.to_ascii_lowercase();
        if healthy_reviewer_models.contains(&low)
            && !is_unrequested_speed_premium(&cand.0)
            && seen_sac_models.insert(low)
        {
            let reason = if requested_set.contains(&cand.0.to_ascii_lowercase()) {
                "explicit_requested_area_chair"
            } else {
                "auto_area_chair"
            };
            sac_order.push((cand.0.clone(), cand.1.clone(), cand.2.clone(), reason));
        }
    }
    for cand in &sac_pool {
        let low = cand.0.to_ascii_lowercase();
        if seen_sac_models.insert(low) {
            let reason = if requested_set.contains(&cand.0.to_ascii_lowercase()) {
                "explicit_requested_area_chair"
            } else {
                "auto_area_chair"
            };
            sac_order.push((cand.0.clone(), cand.1.clone(), cand.2.clone(), reason));
        }
    }
    let mut sac_result: Option<(String, String, Value)> = None;
    let mut sac_errors: Vec<String> = Vec::new();
    // If the user explicitly requested a `local_cli`-only `ac_model` (e.g. `gemini-4-helium`
    // via `local_cli:antigravity`), try it FIRST before auto-discovered HTTP fallbacks.
    if let Some(ref cli_ac) = explicit_ac_cli {
        match call_local_cli_model_json(
            ctx.workspace,
            conv_id,
            cli_ac,
            &sac_sys,
            &sac_user,
            vision_image_paths,
        ) {
            Ok((parsed, _)) => {
                sac_result = Some((
                    cli_ac.model_id.clone(),
                    cli_ac.creator_family.clone(),
                    parsed,
                ));
            }
            Err(e) => sac_errors.push(format!(
                "{} (local_cli explicit ac_model): {e}",
                cli_ac.model_id
            )),
        }
    }
    if sac_result.is_none() {
        for (m_id, fam, routes, sac_reason) in &sac_order {
            match call_resolved_model_json(
                owner_id,
                data_root,
                oauth_mgr,
                circuit_breaker,
                conv_id,
                "paper_panel_review:area_chair",
                sac_reason,
                m_id,
                routes,
                &sac_sys,
                &sac_user,
                vision_images,
                PANEL_SAC_MAX_TOKENS,
                cancel,
            ) {
                Ok((parsed, _)) => {
                    sac_result = Some((m_id.clone(), fam.clone(), parsed));
                    break;
                }
                Err(e) => sac_errors.push(format!("{m_id}: {e}")),
            }
        }
    }
    // Cross-runtime `local_cli` SAC fallback when HTTP SAC candidates fail or are empty
    if sac_result.is_none() {
        let mut cli_sac_pool: Vec<&LocalCliCandidate> = sac_cli_pool_all
            .iter()
            .filter(|c| {
                !tried_models.contains(&c.model_id.to_ascii_lowercase())
                    && !reviewer_families.contains(&c.creator_family.to_ascii_lowercase())
            })
            .collect();
        for c in &sac_cli_pool_all {
            if !tried_models.contains(&c.model_id.to_ascii_lowercase())
                && !cli_sac_pool.iter().any(|x| x.model_id == c.model_id)
            {
                cli_sac_pool.push(c);
            }
        }
        for c in &healthy_cli_candidates {
            if !cli_sac_pool.iter().any(|x| x.model_id == c.model_id) {
                cli_sac_pool.push(c);
            }
        }
        if cli_sac_pool.is_empty() {
            cli_sac_pool.extend(sac_cli_pool_all.iter());
        }
        for cand in cli_sac_pool {
            match call_local_cli_model_json(
                ctx.workspace,
                conv_id,
                cand,
                &sac_sys,
                &sac_user,
                vision_image_paths,
            ) {
                Ok((parsed, _)) => {
                    sac_result = Some((cand.model_id.clone(), cand.creator_family.clone(), parsed));
                    break;
                }
                Err(e) => sac_errors.push(format!("{} (local_cli): {e}", cand.model_id)),
            }
        }
    }
    let (sac_model, sac_family, sac_json) = sac_result.ok_or_else(|| {
        format!(
            "all Senior Area Chair calls failed: {}",
            sac_errors.join("; ")
        )
    })?;
    let sac_overall = sac_json["venue_overall"]
        .as_f64()
        .or_else(|| sac_json["overall"].as_f64())
        .unwrap_or_else(|| {
            reviewers.iter().map(|r| r.venue_overall).sum::<f64>() / (reviewers.len().max(1) as f64)
        })
        .clamp(bar.scale_min, bar.scale_max);
    let sac_decision = iteration::normalize_ccfa_decision(sac_json["decision"].as_str())
        .unwrap_or_else(|| iteration::decision_from_venue_score(&venue, sac_overall))
        .to_string();
    let revision_plan: Vec<RevisionPlanItem> = sac_json["revision_plan"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let act = item["action"].as_str()?.trim();
                    if act.is_empty() {
                        return None;
                    }
                    let stage_str = item["target_stage"].as_str().unwrap_or("draft");
                    let target_stage = match stage_str.trim().to_ascii_lowercase().as_str() {
                        "deliver" => RollbackStage::Deliver,
                        "render" => RollbackStage::Render,
                        "visuals" => RollbackStage::Visuals,
                        "evidence" => RollbackStage::Evidence,
                        "novelty" => RollbackStage::Novelty,
                        "survey" => RollbackStage::Survey,
                        "outline" => RollbackStage::Outline,
                        "ideate" => RollbackStage::Ideate,
                        "restart_from_scratch" => RollbackStage::RestartFromScratch,
                        _ => RollbackStage::Draft,
                    };
                    Some(RevisionPlanItem {
                        section: item["section"].as_str().unwrap_or("general").to_string(),
                        target_stage,
                        action: act.to_string(),
                        priority: item["priority"].as_str().unwrap_or("high").to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let area_chair = AreaChairSynthesis {
        model_id: sac_model.clone(),
        creator_family: sac_family.clone(),
        decision: sac_decision,
        venue_overall: sac_overall,
        rationale: sac_json["rationale"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string(),
        fatal_flaws: parse_string_vec(sac_json.get("fatal_flaws")),
        revision_plan,
        recommended_action: sac_json["recommended_action"]
            .as_str()
            .and_then(IterationAction::parse),
    };

    let mut ledger = load_or_init_ledger(&project_dir, &manuscript_rel, &venue);
    let prior_stalled = ledger.current_generation_stalled();
    let mut receipt: MultiModelPanelReceipt = iteration::evaluate_multi_model_panel(
        &venue,
        &pdf_sha256,
        &manuscript_rel,
        now_millis(),
        ctx.current_model,
        reviewers,
        area_chair,
        prior_stalled,
    );
    if completeness_audit.active && !completeness_audit.passed {
        for err in &completeness_audit.blocking_errors {
            if !receipt.blocking_gaps.contains(err) {
                receipt.blocking_gaps.push(err.clone());
            }
        }
        receipt.accepted_ccfa = false;
        if receipt.next_action == IterationAction::AcceptReady {
            receipt.next_action = if completeness_audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("related_work"))
            {
                IterationAction::ExpandSurveyAndPositioning
            } else {
                IterationAction::PolishWritingAndLayout
            };
            receipt.rollback_stage = receipt.next_action.rollback_stage();
        }
    }
    // Hard deterministic publication-craft & visual anti-AI-slop acceptance gates:
    // prevent optimistic LLM reviewers from rubber-stamping report-dump prose, oversized/cluttered
    // abstracts, cramming hacks, slash-crammed microscopic tables, AI-slop KPI cards, or unaudited figures.
    let mut visual_blocker = false;
    let mut craft_blocker = false;
    if !publication_craft_audit.passed {
        craft_blocker = true;
        for err in &publication_craft_audit.blocking_errors {
            if err.contains("wide_figure") {
                visual_blocker = true;
            }
            if !receipt.blocking_gaps.contains(err) {
                receipt.blocking_gaps.push(err.clone());
            }
        }
    }
    for rel_graphic in &unverified_main_body_figures {
        visual_blocker = true;
        let msg = format!(
            "figure.unverified_manuscript_figure: main-body graphic '{rel_graphic}' lacks a verified SHA-256 audit receipt"
        );
        if !receipt.blocking_gaps.contains(&msg) {
            receipt.blocking_gaps.push(msg);
        }
    }
    if let Some(ref fsa) = figure_style_audit {
        if !fsa.passed {
            visual_blocker = true;
            for err in &fsa.blocking_errors {
                if !receipt.blocking_gaps.contains(err) {
                    receipt.blocking_gaps.push(err.clone());
                }
            }
        }
    }
    // Hard-block acceptance if ANY main-body figure fails the SHA-256-verified Dual-Channel
    // Visual Jury (blind 15s comprehension, aesthetic craft, manuscript faithfulness, exemplar parity).
    if figure_visual_audit_coverage.total_main_body_figures > 0
        && !figure_visual_audit_coverage.passed
    {
        visual_blocker = true;
        for err in &figure_visual_audit_coverage.blocking_errors {
            if !receipt.blocking_gaps.contains(err) {
                receipt.blocking_gaps.push(err.clone());
            }
        }
    }
    if visual_blocker || craft_blocker {
        receipt.accepted_ccfa = false;
        if receipt.next_action == IterationAction::AcceptReady {
            receipt.next_action = if visual_blocker {
                IterationAction::UpgradeFiguresAndVisuals
            } else {
                IterationAction::PolishWritingAndLayout
            };
            receipt.rollback_stage = receipt.next_action.rollback_stage();
        }
    }
    // Apply diff-bound rebuttal resolutions & block superficial/cosmetic edits!
    let cosmetic_blocks = issue_ledger.apply_resolutions(&all_issue_resolutions, &pdf_sha256);
    if !cosmetic_blocks.is_empty() {
        for blk in &cosmetic_blocks {
            if !receipt.blocking_gaps.contains(blk) {
                receipt.blocking_gaps.push(blk.clone());
            }
        }
        receipt.accepted_ccfa = false;
        if receipt.next_action == IterationAction::AcceptReady {
            receipt.next_action = IterationAction::RunExperimentsOrDeepAnalysis;
            receipt.rollback_stage = receipt.next_action.rollback_stage();
        }
    }
    // Enforce deterministic PDF physical layout physics & four-way metric reconciliation blocks!
    if let Some(ref phys) = pdf_layout_physics {
        if phys.active && !phys.passed {
            for err in &phys.blocking_errors {
                if !receipt.blocking_gaps.contains(err) {
                    receipt.blocking_gaps.push(err.clone());
                }
            }
            receipt.accepted_ccfa = false;
            if receipt.next_action == IterationAction::AcceptReady {
                receipt.next_action = IterationAction::PolishWritingAndLayout;
                receipt.rollback_stage = receipt.next_action.rollback_stage();
            }
        }
    }
    if four_way_reconcile.active && !four_way_reconcile.passed {
        for err in &four_way_reconcile.blocking_errors {
            if !receipt.blocking_gaps.contains(err) {
                receipt.blocking_gaps.push(err.clone());
            }
        }
        receipt.accepted_ccfa = false;
        if receipt.next_action == IterationAction::AcceptReady {
            receipt.next_action = IterationAction::RunExperimentsOrDeepAnalysis;
            receipt.rollback_stage = receipt.next_action.rollback_stage();
        }
    }
    // Hard-block acceptance if `.tofu/proof_audit.json` reports a verified counterexample or unsound theorem.
    if proof_audit_coverage.active && !proof_audit_coverage.passed {
        for err in &proof_audit_coverage.blocking_errors {
            if !receipt.blocking_gaps.contains(err) {
                receipt.blocking_gaps.push(err.clone());
            }
        }
        receipt.accepted_ccfa = false;
        receipt.next_action = IterationAction::ReframeNoveltyAndMethod;
        receipt.rollback_stage = RollbackStage::Novelty;
    }
    // Hard-block acceptance if main-experiment models are superseded legacy generations or
    // benchmarks omit contemporary peer suites (preventing optimistic LLM panels from rubber-stamping stale setups).
    if !pre_writing_readiness.currency_blocking_gaps.is_empty() {
        for gap in &pre_writing_readiness.currency_blocking_gaps {
            if !receipt.blocking_gaps.contains(gap) {
                receipt.blocking_gaps.push(gap.clone());
            }
        }
        receipt.accepted_ccfa = false;
        receipt.next_action = IterationAction::RunExperimentsOrDeepAnalysis;
        receipt.rollback_stage = RollbackStage::Evidence;
    }
    let retired_stale_issues =
        issue_ledger.reconcile_stale_issues(&receipt, &presented_issue_ids, &all_issue_resolutions);
    issue_ledger.sync_from_panel_receipt(&receipt);
    let _ = write_json_atomic(
        &project_dir.join(".tofu/issue_ledger.json"),
        &serde_json::to_value(&issue_ledger).unwrap_or(Value::Null),
    );
    ledger.record_panel(&receipt);
    let figures_all_passed = unverified_main_body_figures.is_empty()
        && figure_style_audit
            .as_ref()
            .map(|f| f.passed)
            .unwrap_or(true)
        && (figure_visual_audit_coverage.total_main_body_figures == 0
            || figure_visual_audit_coverage.passed);
    let strategic_pivot_diagnosis = iteration::diagnose_strategic_pivot(
        &receipt,
        &ledger,
        publication_craft_audit.passed,
        pre_writing_readiness.currency_blocking_gaps.is_empty(),
        figures_all_passed,
        proof_audit_coverage.active && !proof_audit_coverage.passed,
    );
    receipt.strategic_pivot_diagnosis = strategic_pivot_diagnosis.clone();
    let mut receipt_val = serde_json::to_value(&receipt)
        .map_err(|e| format!("failed to serialize panel receipt: {e}"))?;
    receipt_val["request_sha256"] = json!(review_key);
    write_json_atomic(
        &project_dir.join(".tofu/paper_panel_review.json"),
        &receipt_val,
    )?;
    if project_dir != ctx.workspace {
        // Mirror only if workspace has no conflicting receipt or matches single-paper layout.
        let ws_panel = ctx.workspace.join(".tofu/paper_panel_review.json");
        if !ws_panel.exists() {
            let _ = write_json_atomic(&ws_panel, &receipt_val);
        }
    }
    save_ledger(&project_dir, &ledger)?;
    save_panel_review_snapshot(&project_dir);

    Ok(json!({
        "ok": true,
        "accepted_ccfa": receipt.accepted_ccfa,
        "unbiased_multi_model": receipt.unbiased_multi_model,
        "independent_model_count": receipt.independent_model_count,
        "distinct_creator_families": receipt.distinct_creator_families,
        "consensus_decision": receipt.consensus_decision,
        "ac_venue_overall": receipt.ac_venue_overall,
        "mean_venue_overall": receipt.mean_venue_overall,
        "scale_max": receipt.acceptance_bar.scale_max,
        "next_action": receipt.next_action,
        "rollback_stage": receipt.rollback_stage,
        "strategic_pivot_diagnosis": strategic_pivot_diagnosis,
        "generation": ledger.current_generation,
        "generation_stalled": ledger.current_generation_stalled(),
        "vision_images_attached": vision_images.len(),
        "page_sheets_attached": page_sheets_attached,
        "publication_craft_audit": publication_craft_audit,
        "pdf_layout_physics": pdf_layout_physics,
        "four_way_reconciliation": four_way_reconcile,
        "proof_audit": proof_audit_coverage,
        "scientific_bar_audit": pre_writing_readiness.evidence.scientific_bar,
        "novelty_delta_matrix": novelty_delta_matrix,
        "experiment_currency": pre_writing_readiness.evidence.currency,
        "currency_blocking_gaps": pre_writing_readiness.currency_blocking_gaps,
        "open_issue_count": issue_ledger.open_issues().len(),
        "retired_stale_issue_count": retired_stale_issues,
        "issue_ledger_path": rel_display(ctx.workspace, &project_dir.join(".tofu/issue_ledger.json")),
        "figure_style_audit": figure_style_audit,
        "figure_visual_audit": figure_visual_audit_coverage,
        "unverified_main_body_figures": unverified_main_body_figures,
        "reviewer_errors": reviewer_errors,
        "receipt_path": rel_display(ctx.workspace, &project_dir.join(".tofu/paper_panel_review.json")),
        "receipt": receipt,
    })
    .to_string())
}

/// Run an independent adversarial theorem/proof counterexample verifier (excluding the author
/// model when an independent route is available) and persist `.tofu/proof_audit.json`.
pub(super) fn run_adversarial_proof_verification(
    ctx: &PaperPanelContext<'_>,
    project_dir: &Path,
    extracted: &proof_audit::ExtractedFormalClaims,
    args: &Value,
) -> Result<proof_audit::ProofAuditReceipt, String> {
    let requested_models = parse_requested_models_with_single(args);
    let excluded_models = parse_excluded_model_set(args);
    let resolver = build_resolver(ctx)?;
    let mut candidates = resolver
        .resolve_diverse_review_panel_routes_with_health(
            ctx.owner_user_id,
            ctx.tenant_id,
            ctx.current_model,
            &requested_models,
            12,
            ctx.circuit_breaker.map(Arc::as_ref),
        )
        .unwrap_or_default();
    candidates.retain(|(m_id, _, _)| !model_is_excluded(m_id, &excluded_models));
    let mut local_cli_candidates =
        discover_local_cli_panel_candidates(ctx, ctx.current_model, &requested_models, 6);
    local_cli_candidates.retain(|c| !model_is_excluded(&c.model_id, &excluded_models));
    if candidates.is_empty() && local_cli_candidates.is_empty() {
        return Err(
            "no authorized HTTP or local_cli model available for adversarial proof verification"
                .to_string(),
        );
    }

    let (sys_prompt, user_prompt) =
        proof_audit::build_adversarial_proof_verifier_prompts(extracted);
    let mut errors: Vec<String> = Vec::new();
    let mut parsed_result: Option<(String, String, Value)> = None;

    for (model_id, family, routes) in &candidates {
        match call_resolved_model_json(
            ctx.owner_user_id,
            ctx.data_root,
            ctx.oauth_manager,
            ctx.circuit_breaker,
            ctx.conversation_id,
            "paper_proof_verifier",
            "adversarial_theorem_proof_audit",
            model_id,
            routes,
            &sys_prompt,
            &user_prompt,
            &[],
            PANEL_REVIEW_MAX_TOKENS,
            ctx.cancel,
        ) {
            Ok((val, _)) => {
                parsed_result = Some((model_id.clone(), family.clone(), val));
                break;
            }
            Err(e) => errors.push(format!("{model_id}: {e}")),
        }
    }
    if parsed_result.is_none() {
        for cand in &local_cli_candidates {
            match call_local_cli_model_json(
                ctx.workspace,
                ctx.conversation_id,
                cand,
                &sys_prompt,
                &user_prompt,
                &[],
            ) {
                Ok((val, _)) => {
                    parsed_result = Some((cand.model_id.clone(), cand.creator_family.clone(), val));
                    break;
                }
                Err(e) => errors.push(format!("{} (local_cli): {e}", cand.model_id)),
            }
        }
    }
    let (verifier_model, verifier_family, val) = parsed_result.ok_or_else(|| {
        format!(
            "adversarial proof verification failed across all routes: {}",
            errors.join("; ")
        )
    })?;

    let mut claims: Vec<proof_audit::ProofClaimVerdict> = Vec::new();
    if let Some(arr) = val.get("claims").and_then(Value::as_array) {
        for item in arr {
            let label = item
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("unnamed")
                .trim()
                .to_string();
            let kind = item
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("claim")
                .trim()
                .to_string();
            let counterexample = item
                .get("counterexample")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let counterexample_found = item
                .get("counterexample_found")
                .and_then(Value::as_bool)
                .unwrap_or(!counterexample.is_empty());
            let sound = item
                .get("sound")
                .and_then(Value::as_bool)
                .unwrap_or(!counterexample_found)
                && !counterexample_found;
            claims.push(proof_audit::ProofClaimVerdict {
                label,
                kind,
                sound,
                counterexample_found,
                counterexample,
                assumption_gaps: parse_string_vec(item.get("assumption_gaps")),
                theory_to_algorithm_gap: item
                    .get("theory_to_algorithm_gap")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                minimal_fix: item
                    .get("minimal_fix")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_string(),
            });
        }
    }
    let all_sound = val
        .get("all_sound")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| claims.iter().all(|c| c.sound && !c.counterexample_found))
        && claims.iter().all(|c| c.sound && !c.counterexample_found);
    let summary = val
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();

    let receipt = proof_audit::ProofAuditReceipt {
        schema: proof_audit::PROOF_AUDIT_SCHEMA.to_string(),
        claims_sha256: extracted.claims_sha256.clone(),
        formal_claim_count: extracted.formal_claim_count,
        proof_count: extracted.proof_count,
        algorithm_count: extracted.algorithm_count,
        verifier_model,
        verifier_family,
        evaluated_at_ms: now_millis(),
        all_sound,
        claims,
        summary,
    };
    let receipt_val = serde_json::to_value(&receipt)
        .map_err(|e| format!("failed to serialize proof_audit receipt: {e}"))?;
    write_json_atomic(&project_dir.join(".tofu/proof_audit.json"), &receipt_val)?;
    Ok(receipt)
}

// ── Live Multi-Source Literature Survey & Novelty Prosecution ────────────

fn url_encode_query(q: &str) -> String {
    let mut out = String::with_capacity(q.len() * 2);
    for b in q.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn atom_tag_text(segment: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = segment.find(&open)? + open.len();
    let end = segment[start..].find(&close)? + start;
    Some(
        segment[start..end]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn parse_arxiv_atom_records(xml: &str) -> Vec<Value> {
    let mut records = Vec::new();
    for segment in xml.split("<entry>").skip(1) {
        let Some(raw_id) = atom_tag_text(segment, "id") else {
            continue;
        };
        let arxiv_id = raw_id
            .rsplit('/')
            .next()
            .unwrap_or("")
            .split('v')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if arxiv_id.is_empty() {
            continue;
        }
        let title = atom_tag_text(segment, "title").unwrap_or_default();
        let summary = atom_tag_text(segment, "summary").unwrap_or_default();
        let year = atom_tag_text(segment, "published")
            .and_then(|s| s.get(0..4).and_then(|y| y.parse::<i64>().ok()))
            .unwrap_or(0);
        records.push(json!({
            "arxiv_id": arxiv_id,
            "title": title,
            "abstract": summary,
            "year": if year > 0 { json!(year) } else { Value::Null },
            "venue": "arXiv",
        }));
    }
    records
}

/// True when `venue` targets a Computer Science / AI / NLP / ML / CV conference
/// (so OpenAlex & arXiv novelty retrieval should scope to CS/AI instead of pulling
/// humanities, astrophysics, or neuroanatomy homonyms).
pub(super) fn is_cs_ai_venue(venue: &str) -> bool {
    let lc = venue.trim().to_ascii_lowercase();
    if lc.is_empty() {
        return true;
    }
    const CS_MARKERS: &[&str] = &[
        "acl",
        "emnlp",
        "naacl",
        "eacl",
        "arr",
        "colm",
        "icml",
        "neurips",
        "nips",
        "iclr",
        "cvpr",
        "iccv",
        "eccv",
        "aaai",
        "ijcai",
        "kdd",
        "sigir",
        "www",
        "ccf-a",
        "nlp",
        "machine learning",
        "artificial intelligence",
        "computer",
        "systems",
        "sosp",
        "osdi",
        "icse",
        "pldi",
        "sigmod",
        "vldb",
        "ccs",
    ];
    CS_MARKERS.iter().any(|m| lc.contains(m))
}

pub(super) fn build_openalex_works_url(query: &str, limit: usize, cs_filter: bool) -> String {
    let filter_param = if cs_filter {
        // OpenAlex canonical field ID 17 = Computer Science (external taxonomy ID).
        "&filter=primary_topic.field.id:17"
    } else {
        ""
    };
    format!(
        "https://api.openalex.org/works?search={}&per-page={}{filter_param}&sort=relevance_score:desc&select=id,doi,title,publication_year,cited_by_count,primary_location,ids,abstract_inverted_index",
        url_encode_query(query),
        limit.clamp(1, 20)
    )
}

pub(super) fn build_arxiv_search_url(query: &str, limit: usize, cs_filter: bool) -> Option<String> {
    const ARXIV_STOP: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "from",
        "into",
        "under",
        "over",
        "via",
        "using",
        "without",
        "when",
        "what",
        "why",
        "how",
        "does",
        "can",
        "not",
        "all",
        "are",
        "its",
        "our",
        "their",
        "this",
        "that",
        "baseline",
        "comparison",
        "survey",
        "benchmark",
        "failure",
        "limitation",
        "analysis",
    ];
    let mut terms: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for raw in query.split_whitespace() {
        let clean: String = raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let lc = clean.to_ascii_lowercase();
        if lc.len() < 3 || ARXIV_STOP.contains(&lc.as_str()) {
            continue;
        }
        if seen.insert(lc) {
            terms.push(clean);
            if terms.len() >= 4 {
                break;
            }
        }
    }
    if terms.is_empty() {
        terms = query
            .split_whitespace()
            .take(3)
            .map(str::to_string)
            .collect();
    }
    if terms.is_empty() {
        return None;
    }
    let term_expr = terms
        .iter()
        .map(|t| format!("all:{}", url_encode_query(t)))
        .collect::<Vec<_>>()
        .join("+AND+");
    let expr = if cs_filter {
        format!("(cat:cs.CL+OR+cat:cs.LG+OR+cat:cs.AI+OR+cat:cs.SE+OR+cat:cs.IR+OR+cat:cs.CV)+AND+({term_expr})")
    } else {
        term_expr
    };
    Some(format!(
        "https://export.arxiv.org/api/query?search_query={expr}&start=0&max_results={}&sortBy=relevance&sortOrder=descending",
        limit.clamp(1, 15)
    ))
}

fn fetch_openalex_neighbors_scoped(
    _web_cfg: &WebToolConfig,
    _cancel: &CancelToken,
    query: &str,
    limit: usize,
    cs_filter: bool,
) -> Vec<Value> {
    let url = build_openalex_works_url(query, limit, cs_filter);
    let Ok(bytes) = super::paper_domain::http_get_bytes(&url, 4 * 1024 * 1024) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_slice::<Value>(&bytes) else {
        return Vec::new();
    };
    val.get("results")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(discovery_lit::openalex_record).collect())
        .unwrap_or_default()
}

fn fetch_arxiv_neighbors(
    _web_cfg: &WebToolConfig,
    _cancel: &CancelToken,
    query: &str,
    limit: usize,
) -> Vec<Value> {
    fetch_arxiv_neighbors_scoped(_web_cfg, _cancel, query, limit, true)
}

fn fetch_arxiv_neighbors_scoped(
    _web_cfg: &WebToolConfig,
    _cancel: &CancelToken,
    query: &str,
    limit: usize,
    cs_filter: bool,
) -> Vec<Value> {
    let Some(url) = build_arxiv_search_url(query, limit, cs_filter) else {
        return Vec::new();
    };
    let Ok(bytes) = super::paper_domain::http_get_bytes(&url, 4 * 1024 * 1024) else {
        return Vec::new();
    };
    let xml = String::from_utf8_lossy(&bytes);
    parse_arxiv_atom_records(&xml)
}

fn extract_braced_arg(s: &str, open_brace_idx: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_brace_idx).copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0usize;
    let mut i = open_brace_idx;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 2;
                continue;
            }
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((s[open_brace_idx + 1..i].to_string(), i + 1));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn strip_latex_title_markup(raw: &str) -> String {
    // Expand `\texorpdfstring{tex}{pdf}` -> `pdf` with brace balancing first.
    let mut s = raw.to_string();
    while let Some(pos) = s.find("\\texorpdfstring") {
        let after = pos + "\\texorpdfstring".len();
        let rest = &s[after..];
        let ws1 = rest.len() - rest.trim_start().len();
        if let Some((_, end1)) = extract_braced_arg(&s, after + ws1) {
            let rest2 = &s[end1..];
            let ws2 = rest2.len() - rest2.trim_start().len();
            if let Some((pdf_text, end2)) = extract_braced_arg(&s, end1 + ws2) {
                s.replace_range(pos..end2, &format!(" {pdf_text} "));
                continue;
            }
        }
        break;
    }
    // Strip common formatting commands while preserving their braced text.
    if let Ok(re_fmt) = regex::Regex::new(
        r"\\(?:textbf|textit|emph|texttt|textsc|mathrm|mathbf|mathit|text)\{([^{}]*)\}",
    ) {
        for _ in 0..3 {
            let next = re_fmt.replace_all(&s, "$1").into_owned();
            if next == s {
                break;
            }
            s = next;
        }
    }
    let cleaned = s.replace("\\\\", " ").replace('~', " ");
    let cleaned = regex::Regex::new(r"\\[a-zA-Z]+\*?")
        .map(|re| re.replace_all(&cleaned, " ").into_owned())
        .unwrap_or(cleaned);
    cleaned
        .replace(['{', '}'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_tex_title_and_abstract(main_tex_text: &str) -> (String, String) {
    let title = regex::Regex::new(r"\\(?:icml)?title(?:\[[^\]]*\])?\s*\{")
        .ok()
        .and_then(|re| re.find(main_tex_text))
        .and_then(|m| extract_braced_arg(main_tex_text, m.end() - 1))
        .map(|(inner, _)| strip_latex_title_markup(&inner))
        .unwrap_or_default();
    let abstract_txt = regex::Regex::new(r"\\begin\{abstract\}([\s\S]*?)\\end\{abstract\}")
        .ok()
        .and_then(|re| re.captures(main_tex_text))
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    (title, abstract_txt)
}

fn normalize_title_tokens(t: &str) -> HashSet<String> {
    t.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() >= 4)
        .map(str::to_string)
        .collect()
}

fn build_relaxed_topic_query(title: &str, abstract_text: &str) -> String {
    const STOP: &[&str] = &[
        "the",
        "and",
        "for",
        "with",
        "from",
        "into",
        "under",
        "over",
        "via",
        "using",
        "without",
        "when",
        "what",
        "why",
        "how",
        "does",
        "can",
        "not",
        "all",
        "are",
        "its",
        "our",
        "their",
        "this",
        "that",
        "through",
        "toward",
        "towards",
        "beyond",
        "between",
        "across",
        "based",
        "study",
        "analysis",
        "approach",
        "method",
        "framework",
        "system",
        "large",
        "models",
        "model",
        "language",
        "paper",
        "two-stage",
        "lossless",
        "large-catalog",
    ];
    let mut terms = Vec::new();
    let mut seen = HashSet::new();
    for raw in title
        .split_whitespace()
        .chain(abstract_text.split_whitespace())
    {
        let clean: String = raw
            .chars()
            .filter(|c| c.is_alphanumeric() || *c == '-')
            .collect();
        let lc = clean.to_ascii_lowercase();
        if lc.len() < 4 || STOP.contains(&lc.as_str()) {
            continue;
        }
        if seen.insert(lc) {
            terms.push(clean);
            if terms.len() >= 4 {
                break;
            }
        }
    }
    terms.join(" ")
}

fn cap_degraded_retrieval_prosecution(verdict: &mut Value) {
    let Some(obj) = verdict.as_object_mut() else {
        return;
    };
    obj.insert("retrieval_degraded".to_string(), json!(true));
    if obj
        .get("collision_severity")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("fatal"))
    {
        obj.insert("collision_severity".to_string(), json!("inconclusive"));
        let note = "External literature retrieval returned 0 records (offline/rate-limited); downgraded automatic fatal collision to inconclusive until live prior-art retrieval succeeds.";
        let existing = obj
            .get("verdict")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        obj.insert(
            "verdict".to_string(),
            json!(if existing.is_empty() {
                note.to_string()
            } else {
                format!("{existing} [{note}]")
            }),
        );
    }
}

/// Execute `paper_novelty_audit`: live multi-source peer literature survey completeness check
/// (OpenAlex + arXiv across taxonomy queries) + independent-model adversarial novelty prosecution.
pub fn run_paper_novelty_audit(
    ctx: &PaperPanelContext<'_>,
    args: &Value,
) -> Result<String, String> {
    let (project_dir, main_tex, pdf_path, meta) = resolve_manuscript_paths(ctx.workspace, args)?;
    let venue = args
        .get("venue")
        .and_then(Value::as_str)
        .or_else(|| meta["venue"].as_str())
        .unwrap_or("CCF-A Main Conference")
        .to_string();
    let main_tex_raw = std::fs::read_to_string(&main_tex).unwrap_or_default();
    let (extracted_title, extracted_abstract) = extract_tex_title_and_abstract(&main_tex_raw);
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&extracted_title)
        .to_string();
    let abstract_text = args
        .get("abstract")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&extracted_abstract)
        .to_string();
    if title.is_empty() && abstract_text.is_empty() {
        return Err(
            "paper_novelty_audit could not find a title or abstract; pass `title` or ensure main.tex contains \\title{...}"
                .to_string(),
        );
    }

    let method_terms = parse_string_vec(args.get("method_terms"));
    let problem_terms = parse_string_vec(args.get("problem_terms"));
    let queries =
        discovery_lit::build_comprehensive_survey_queries(&title, &method_terms, &problem_terms);

    // Collect existing cited titles, bib keys, and fallback records from the project's bibliography.
    let mut existing_bib_titles: Vec<HashSet<String>> = Vec::new();
    let mut existing_bib_keys: HashSet<String> = HashSet::new();
    let mut local_bib_neighbors: Vec<Value> = Vec::new();
    let main_rel = main_tex
        .strip_prefix(&project_dir)
        .unwrap_or(&main_tex)
        .to_string_lossy()
        .replace('\\', "/");
    if let Ok((_, bib_files)) = tex_diagnostics::expand_entry_sources(&project_dir, &main_rel) {
        for (name, content, _) in &bib_files {
            for entry in bib_citations::collect_bib_entries(content, name) {
                if let Some(key) = entry.get("key").and_then(Value::as_str) {
                    existing_bib_keys.insert(key.to_lowercase());
                }
                if let Some(t) = entry.get("title").and_then(Value::as_str) {
                    if !t.trim().is_empty() {
                        existing_bib_titles.push(normalize_title_tokens(t));
                        if local_bib_neighbors.len() < 18 {
                            local_bib_neighbors.push(json!({
                                "id": entry.get("key").cloned().unwrap_or(Value::Null),
                                "title": t.trim(),
                                "year": entry.get("year").cloned().unwrap_or(Value::Null),
                                "venue": entry.get("venue").or_else(|| entry.get("booktitle")).or_else(|| entry.get("journal")).cloned().unwrap_or(Value::Null),
                                "doi": entry.get("doi").cloned().unwrap_or(Value::Null),
                                "summary": "Cited in manuscript bibliography (local BibTeX fallback).",
                                "selection_role": "local_bib_fallback",
                            }));
                        }
                    }
                }
            }
        }
    }

    // Retrieve multi-angle prior art from OpenAlex + arXiv (CS/AI-scoped for CS venues).
    let cs_filter = is_cs_ai_venue(&venue);
    let current_year = discovery_lit::current_utc_year();
    let mut corpus =
        discovery_lit::DiscoveryCorpusState::new(&format!("{title} {abstract_text}"), 25);
    let mut query_receipts = Vec::new();
    for (family, q) in queries.iter().take(5) {
        let oa = fetch_openalex_neighbors_scoped(ctx.web_config, ctx.cancel, q, 8, cs_filter);
        let ax = fetch_arxiv_neighbors_scoped(ctx.web_config, ctx.cancel, q, 6, cs_filter);
        let mut added = 0usize;
        for rec in oa.iter().chain(ax.iter()) {
            let meta_q = json!({"depth": 0, "family": family, "query": q});
            corpus.accept(rec, &meta_q);
            added += 1;
        }
        query_receipts.push(json!({
            "family": family,
            "query": q,
            "openalex_hits": oa.len(),
            "arxiv_hits": ax.len(),
            "accepted": added,
        }));
    }

    let mut selected_neighbors = corpus.select_balanced_corpus(&[], 18, current_year);
    if selected_neighbors.is_empty() {
        let relaxed_q = build_relaxed_topic_query(&title, &abstract_text);
        if !relaxed_q.is_empty() {
            let oa = fetch_openalex_neighbors_scoped(
                ctx.web_config,
                ctx.cancel,
                &relaxed_q,
                10,
                cs_filter,
            );
            let ax =
                fetch_arxiv_neighbors_scoped(ctx.web_config, ctx.cancel, &relaxed_q, 8, cs_filter);
            let mut added = 0usize;
            for rec in oa.iter().chain(ax.iter()) {
                let meta_q = json!({"depth": 0, "family": "relaxed_fallback", "query": &relaxed_q});
                corpus.accept(rec, &meta_q);
                added += 1;
            }
            query_receipts.push(json!({
                "family": "relaxed_fallback",
                "query": relaxed_q,
                "openalex_hits": oa.len(),
                "arxiv_hits": ax.len(),
                "accepted": added,
            }));
            selected_neighbors = corpus.select_balanced_corpus(&[], 18, current_year);
        }
    }
    let retrieval_degraded = selected_neighbors.is_empty();
    let prosecutor_neighbors: Vec<Value> = if retrieval_degraded {
        local_bib_neighbors.clone()
    } else {
        selected_neighbors.clone()
    };
    let own_title_tokens = normalize_title_tokens(&title);
    let mut missing_key_papers: Vec<Value> = Vec::new();
    let mut covered_neighbors = 0usize;
    let mut frontier_neighbors = 0usize;

    for row in &selected_neighbors {
        let n_title = row["title"].as_str().unwrap_or("");
        let n_tokens = normalize_title_tokens(n_title);
        if n_tokens.is_empty() {
            continue;
        }
        // Skip self-matches if a preprint of this paper already exists.
        let self_overlap = own_title_tokens.intersection(&n_tokens).count();
        if !own_title_tokens.is_empty() && self_overlap * 4 >= own_title_tokens.len() * 3 {
            continue;
        }
        let yr = row["year"].as_i64().unwrap_or(0);
        if yr >= current_year - 1 {
            frontier_neighbors += 1;
        }
        let is_cited = existing_bib_titles.iter().any(|bt| {
            let inter = bt.intersection(&n_tokens).count();
            let denom = bt.len().min(n_tokens.len()).max(1);
            inter * 3 >= denom * 2
        });
        if is_cited {
            covered_neighbors += 1;
        } else {
            missing_key_papers.push(json!({
                "title": n_title,
                "year": row["year"],
                "venue": row["venue"],
                "arxiv_id": row["arxiv_id"],
                "doi": row["doi"],
                "citation_count": row["citation_count"],
                "selection_role": row["selection_role"],
            }));
        }
    }

    // Run independent-model adversarial novelty prosecution using `tofu_paper::novelty_engine`.
    let manuscript_excerpt = take_bounded_chars(
        &extract_manuscript_full_text(&project_dir, &main_tex, pdf_path.as_deref()),
        22_000,
    );
    let idea_payload = json!({
        "title": title,
        "venue": venue,
        "core_mechanism": abstract_text,
        "manuscript_excerpt": manuscript_excerpt,
    });
    let prosecutor_msgs = novelty_engine::build_adversarial_killer_messages(
        &idea_payload,
        &prosecutor_neighbors,
        &venue,
        "en",
    );
    let mut prosecution_result = Value::Null;
    let mut prosecutor_model = None;
    let mut prosecutor_error = None;

    if let Ok(resolver) = build_resolver(ctx) {
        match resolver.resolve_diverse_review_panel_routes_with_health(
            ctx.owner_user_id,
            ctx.tenant_id,
            ctx.current_model,
            &[],
            16,
            ctx.circuit_breaker.map(Arc::as_ref),
        ) {
            Ok(candidates) if !candidates.is_empty() => {
                let sys_text = prosecutor_msgs
                    .as_array()
                    .and_then(|a| a.first())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("You are an adversarial CCF-A novelty prosecutor.");
                let usr_text = prosecutor_msgs
                    .as_array()
                    .and_then(|a| a.get(1))
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or("");
                let mut errs = Vec::new();
                for (model_id, _family, routes) in &candidates {
                    match call_resolved_model_json(
                        ctx.owner_user_id,
                        ctx.data_root,
                        ctx.oauth_manager,
                        ctx.circuit_breaker,
                        ctx.conversation_id,
                        "paper_novelty_audit:prosecutor",
                        "auto_diverse_panel",
                        model_id,
                        routes,
                        sys_text,
                        usr_text,
                        &[],
                        NOVELTY_PROSECUTOR_MAX_TOKENS,
                        ctx.cancel,
                    ) {
                        Ok((raw_verdict, _)) => {
                            prosecutor_model = Some(model_id.clone());
                            let mut norm =
                                novelty_engine::normalize_prosecutor_verdict(&raw_verdict)
                                    .unwrap_or(raw_verdict);
                            if retrieval_degraded {
                                cap_degraded_retrieval_prosecution(&mut norm);
                            }
                            prosecution_result = norm;
                            prosecutor_error = None;
                            break;
                        }
                        Err(e) => errs.push(format!("{model_id}: {e}")),
                    }
                }
                if prosecutor_model.is_none() && !errs.is_empty() {
                    prosecutor_error = Some(errs.join("; "));
                }
            }
            Ok(_) => {
                prosecutor_error =
                    Some("no authorized chat models resolved for novelty prosecution".to_string());
            }
            Err(e) => prosecutor_error = Some(e.to_string()),
        }
    }

    let total_relevant = covered_neighbors + missing_key_papers.len();
    let survey_coverage_ratio = if total_relevant > 0 {
        ((covered_neighbors as f64) / (total_relevant as f64) * 1000.0).round() / 1000.0
    } else {
        0.0
    };
    let assembled_for_frontier = assemble_expanded_tex(&project_dir, &main_tex);
    let target_year =
        pre_writing_gate::infer_target_year(&venue, meta["venue_year"].as_u64().map(|y| y as u32));
    let peer_experiment_frontier = pre_writing_gate::build_peer_frontier_json(
        &assembled_for_frontier,
        &selected_neighbors,
        &venue,
        target_year,
    );
    let frontier_path = project_dir.join(".tofu/peer_experiment_frontier.json");
    let _ = write_json_atomic(&frontier_path, &peer_experiment_frontier);

    let receipt = json!({
        "schema": NOVELTY_AUDIT_SCHEMA,
        "evaluated_at_ms": now_millis(),
        "venue": venue,
        "title": title,
        "bib_entry_count": existing_bib_keys.len(),
        "queries": query_receipts,
        "retrieval_degraded": retrieval_degraded,
        "retrieved_neighbor_count": selected_neighbors.len(),
        "local_bib_fallback_count": if retrieval_degraded { local_bib_neighbors.len() } else { 0 },
        "frontier_neighbor_count": frontier_neighbors,
        "covered_neighbor_count": covered_neighbors,
        "survey_coverage_ratio": survey_coverage_ratio,
        "missing_key_papers": missing_key_papers,
        "peer_experiment_frontier": peer_experiment_frontier,
        "prosecutor_model": prosecutor_model,
        "prosecutor_error": prosecutor_error,
        "prosecution": prosecution_result,
    });
    let out_path = project_dir.join(".tofu/paper_novelty_audit.json");
    write_json_atomic(&out_path, &receipt)?;

    Ok(json!({
        "ok": true,
        "receipt_path": rel_display(ctx.workspace, &out_path),
        "peer_frontier_path": rel_display(ctx.workspace, &frontier_path),
        "survey_coverage_ratio": survey_coverage_ratio,
        "bib_entry_count": existing_bib_keys.len(),
        "missing_key_papers_count": receipt["missing_key_papers"].as_array().map_or(0, Vec::len),
        "peer_experiment_frontier": receipt["peer_experiment_frontier"],
        "prosecutor_model": prosecutor_model,
        "prosecution": prosecution_result,
        "receipt": receipt,
        "next_step_hint": "Cite and position against every genuinely relevant paper in `missing_key_papers` (using `paper_cite_insert`), verify `peer_experiment_frontier.currency_passed == true` (upgrade any superseded models or legacy-only benchmarks before drafting), address every kill attack in `prosecution` (or pivot/restart if novelty is fatally preempted), then re-run `paper_panel_review`."
    })
    .to_string())
}

#[cfg(test)]
#[path = "paper_panel_tests.rs"]
mod tests;
